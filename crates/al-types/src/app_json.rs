//! Typed reading of `app.json`, shared by the workspace index, the native
//! package build, ID allocation and translation.
//!
//! The conversions, field names, runtime versions and messages are the ones
//! alc 18.0.43.1464 applies, read from its output on one manifest per field
//! and value type and from `NavAppManifestCompatibility` in
//! `Microsoft.Dynamics.Nav.CodeAnalysis.dll`. Standard route checked:
//! `al_project::project::load_app_manifest` is a strict serde structure that
//! stops at its first error and has no path for a problem, so it can not say
//! which fields of a manifest are wrong.

use std::path::Path;

use serde_json::{Map, Value};

use crate::regular_file::{read_regular_text_file, MAX_APP_JSON_BYTES};

/// The runtime alc compiles for when `app.json` names none.
pub const DEFAULT_RUNTIME: &str = "18.0";

/// The values of one `app.json`. An absent field has alc's default, and a
/// field with a value of the wrong type has the default and a [`Problem`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AppJson {
    /// Lower case with hyphens and without braces when it is a GUID.
    pub id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
    pub brief: String,
    pub description: String,
    pub privacy_statement: String,
    pub eula: String,
    pub help: String,
    pub help_base_url: String,
    pub context_sensitive_help_url: String,
    pub supported_locales: Vec<String>,
    pub url: String,
    pub logo: String,
    pub screenshots: Vec<String>,
    pub platform: String,
    pub application: String,
    /// `test`, the version of the test application older manifests name.
    pub test: String,
    pub runtime: String,
    pub target: Target,
    pub show_my_code: bool,
    pub propagate_dependencies: bool,
    /// From `idRanges`, or from the single `idRange`. Empty when neither has
    /// an entry, which alc reads as every ID.
    pub id_ranges: Vec<(i64, i64)>,
    pub dependencies: Vec<Dependency>,
    pub internals_visible_to: Vec<InternalsVisibleTo>,
    /// The names as declared, known to the compiler or not.
    pub features: Vec<String>,
    /// In declared order and case. alc compares symbols case-sensitively.
    pub preprocessor_symbols: Vec<String>,
    pub suppress_warnings: Vec<String>,
    pub key_vault_urls: Vec<String>,
    pub application_insights_key: String,
    pub application_insights_connection_string: String,
    pub alternate_ids: Vec<String>,
    pub resource_exposure_policy: ResourceExposurePolicy,
    pub source_repository_url: String,
    pub source_commit: String,
    pub build_by: String,
    pub build_url: String,
    /// `None` when absent. alc packs a list of resources, empty or not, as
    /// soon as `app.json` has one of the two fields.
    pub resource_folders: Option<Vec<String>>,
    pub public_resource_folders: Option<Vec<String>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Target {
    #[default]
    Cloud,
    OnPrem,
}

impl Target {
    /// The name alc writes to the package manifest.
    pub fn name(self) -> &'static str {
        match self {
            Target::Cloud => "Cloud",
            Target::OnPrem => "OnPrem",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Dependency {
    pub id: String,
    pub name: String,
    pub publisher: String,
    pub version: String,
}

/// A module allowed to use this app's internals (`internalsVisibleTo`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct InternalsVisibleTo {
    #[serde(alias = "AppId")]
    pub id: String,
    #[serde(alias = "Name")]
    pub name: String,
    #[serde(alias = "Publisher")]
    pub publisher: String,
}
/// Internal access is granted to a module ID and publisher. AL accepts
/// a renamed app under the original grant. Normalize once per manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleIdentity {
    id: String,
    publisher: String,
}

impl ModuleIdentity {
    pub fn new(id: &str, publisher: &str) -> Option<Self> {
        let id = normalized_guid(id)?;
        if id == EMPTY_GUID || publisher.trim().is_empty() {
            return None;
        }
        Some(Self {
            id,
            publisher: publisher.to_lowercase(),
        })
    }

    /// Backing storage counted by the package index.
    pub fn heap_bytes(&self) -> usize {
        self.id.capacity() + self.publisher.capacity()
    }
}

/// The IP-protection policy. `declared` is separate from the flags because alc
/// writes all four attributes when `app.json` has the object at all, and an
/// empty element when it does not.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceExposurePolicy {
    pub declared: bool,
    pub allow_debugging: bool,
    pub allow_downloading_source: bool,
    pub include_source_in_symbol_file: bool,
    pub apply_to_dev_extension: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// No package can be built from the manifest.
    Error,
    Warning,
}

/// One thing wrong with a field of `app.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    /// The field, such as `dependencies[0].id`.
    pub path: String,
    pub kind: ProblemKind,
    /// alc's code, or an `ALN01xx` code where this reader has its own rule.
    pub code: &'static str,
    /// Names the path.
    pub message: String,
}

impl AppJson {
    /// Read a parsed `app.json`. The values are usable whatever the problems
    /// are: a caller that only needs some of them looks at those paths.
    pub fn read(value: &Value) -> (Self, Vec<Problem>) {
        let mut reader = Reader::default();
        let Some(root) = value.as_object() else {
            reader.wrong_type("app.json", "object");
            return (Self::default(), reader.problems);
        };
        let app = reader.manifest(root);
        (app, reader.problems)
    }

    /// The major and minor runtime targeted by this app.
    pub fn runtime_version(&self) -> Option<(u32, u32)> {
        let mut parts = self.runtime.split('.').map(str::parse::<u32>);
        Some((parts.next()?.ok()?, parts.next()?.ok()?))
    }

    /// Whether the app is compiled for runtime `major.minor` or a later one.
    pub fn runtime_is_at_least(&self, major: u32, minor: u32) -> bool {
        self.runtime_version()
            .is_some_and(|own| own >= (major, minor))
    }

    /// Read `app.json` in `project_root`. `Err` says why no values can be
    /// read: no such file, a file [`read_regular_text_file`] refuses, or text
    /// that is not JSON.
    pub fn load(project_root: &Path) -> Result<(Self, Vec<Problem>), String> {
        Self::load_capped(project_root, MAX_APP_JSON_BYTES)
    }

    /// [`AppJson::load`] with the size cap passed in, so a test can use a
    /// small one.
    fn load_capped(project_root: &Path, cap: u64) -> Result<(Self, Vec<Problem>), String> {
        let path = project_root.join("app.json");
        let text = read_regular_text_file(&path, cap)
            .and_then(|text| text.ok_or_else(|| "file not found".to_string()))
            .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;
        // Workspace checks read the same JSONC as the native emitter. Only
        // the emitter reports comments, so a build gets one AL1156.
        let (text, _) = crate::jsonc::normalize_manifest(&text);
        let value: Value = serde_json::from_str(&text)
            .map_err(|error| format!("Invalid {}: {error}", path.display()))?;
        Ok(Self::read(&value))
    }
}

/// `value` as a lower-case GUID with hyphens, or `None` when it is not a GUID.
/// Accepts the three notations `System.Guid` shares with `app.json` files:
/// with hyphens, with hyphens in braces, and 32 digits.
pub fn normalized_guid(value: &str) -> Option<String> {
    let value = value.trim();
    let bare = match value.strip_prefix('{') {
        Some(rest) => rest.strip_suffix('}').filter(|rest| rest.len() == 36)?,
        None => value,
    };
    let digits = match bare.len() {
        32 => bare.to_string(),
        36 => {
            let mut groups = bare.split('-');
            let sized = [8, 4, 4, 4, 12]
                .iter()
                .all(|size| groups.next().is_some_and(|group| group.len() == *size));
            if !sized || groups.next().is_some() {
                return None;
            }
            bare.replace('-', "")
        }
        _ => return None,
    };
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let digits = digits.to_ascii_lowercase();
    Some(format!(
        "{}-{}-{}-{}-{}",
        &digits[..8],
        &digits[8..12],
        &digits[12..16],
        &digits[16..20],
        &digits[20..]
    ))
}

const EMPTY_GUID: &str = "00000000-0000-0000-0000-000000000000";

/// One field of `app.json`, from `NavAppManifestCompatibility`.
struct Field {
    /// Dotted path without list positions.
    path: &'static str,
    /// The first runtime that has the field.
    since: (u32, u32),
    /// The runtime that retired it and the sentence alc adds.
    retired: Option<((u32, u32), &'static str)>,
}

const fn field(path: &'static str, major: u32, minor: u32) -> Field {
    Field {
        path,
        since: (major, minor),
        retired: None,
    }
}

const fn retired(
    path: &'static str,
    since: (u32, u32),
    from: (u32, u32),
    advice: &'static str,
) -> Field {
    Field {
        path,
        since,
        retired: Some((from, advice)),
    }
}

const USE_ID: &str = "The appId dependency value is being deprecated. Use id instead.";

const FIELDS: &[Field] = &[
    field("id", 0, 0),
    field("name", 0, 0),
    field("version", 0, 0),
    field("publisher", 0, 0),
    field("description", 0, 0),
    field("brief", 0, 0),
    retired("capabilities", (0, 0), (4, 0), ""),
    field("privacyStatement", 0, 0),
    field("EULA", 0, 0),
    field("help", 0, 0),
    field("url", 0, 0),
    field("logo", 0, 0),
    field("screenshots", 0, 0),
    field("alternateIds", 12, 2),
    field("target", 0, 0),
    retired(
        "showMyCode",
        (0, 0),
        (8, 0),
        "This property is being deprecated in favor of 'resourceExposurePolicy'.",
    ),
    field("platform", 0, 0),
    field("application", 0, 0),
    retired(
        "test",
        (0, 0),
        (4, 0),
        "This property is being deprecated in favor of explicit dependencies on the test libraries extensions.",
    ),
    field("runtime", 0, 0),
    field("preprocessorSymbols", 6, 0),
    field("idRanges", 3, 0),
    field("idRanges.from", 3, 0),
    field("idRanges.to", 3, 0),
    retired(
        "idRange",
        (0, 0),
        (4, 0),
        "This property is being deprecated in favor of 'idRanges'.",
    ),
    field("idRange.from", 0, 0),
    field("idRange.to", 0, 0),
    field("dependencies", 0, 0),
    field("dependencies.id", 4, 1),
    retired("dependencies.appId", (0, 0), (4, 1), USE_ID),
    field("dependencies.name", 0, 0),
    field("dependencies.publisher", 0, 0),
    field("dependencies.version", 0, 0),
    field("internalsVisibleTo", 4, 0),
    field("internalsVisibleTo.id", 4, 1),
    retired("internalsVisibleTo.appId", (4, 0), (4, 1), USE_ID),
    field("internalsVisibleTo.name", 4, 0),
    field("internalsVisibleTo.publisher", 4, 0),
    field("features", 0, 0),
    field("helpBaseUrl", 2, 0),
    field("supportedLocales", 2, 0),
    field("contextSensitiveHelpUrl", 3, 0),
    retired(
        "applicationInsightsKey",
        (5, 0),
        (7, 2),
        "This property is being deprecated in favor of 'applicationInsightsConnectionString'.",
    ),
    field("keyVaultUrls", 6, 0),
    field("suppressWarnings", 6, 0),
    field("propagateDependencies", 4, 3),
    field("applicationInsightsConnectionString", 7, 2),
    field("resourceExposurePolicy", 8, 0),
    field("resourceExposurePolicy.allowDebugging", 8, 0),
    field("resourceExposurePolicy.allowDownloadingSource", 8, 0),
    field("resourceExposurePolicy.includeSourceInSymbolFile", 8, 0),
    field("resourceExposurePolicy.applyToDevExtension", 10, 0),
    field("source", 12, 0),
    field("source.repositoryUrl", 12, 0),
    field("source.commit", 12, 0),
    field("build", 12, 0),
    field("build.by", 12, 0),
    field("build.url", 12, 0),
    field("resourceFolders", 14, 0),
    field("publicResourceFolders", 18, 0),
];

/// The compiler features that need a runtime version, in upper case.
const FEATURE_SINCE: &[(&str, (u32, u32))] = &[
    ("PERSONALIZATION", (4, 0)),
    ("CONFIGURATION", (4, 0)),
    ("GENERATECAPTIONS", (4, 0)),
    ("ALLTRANSLATIONITEMS", (4, 0)),
    ("EXCLUDEGENERATEDTRANSLATIONS", (4, 0)),
    ("GENERATELOCKEDTRANSLATIONS", (6, 1)),
    ("ALLOWEXTENSIONANDTARGETINSAMEMODULE", (11, 0)),
    ("FULLNAMESPACESCOPE", (17, 1)),
    ("TRANSLATIONSWITHNAMESPACES", (18, 0)),
];

/// The highest minor version released for each major runtime version, from 1.
const RUNTIME_MINORS: &[u32] = &[0, 4, 2, 5, 5, 6, 2, 1, 2, 2, 1, 2, 1, 3, 2, 1, 1, 0];

#[derive(Default)]
struct Reader {
    problems: Vec<Problem>,
    runtime: (u32, u32),
}

impl Reader {
    fn add(&mut self, kind: ProblemKind, code: &'static str, path: &str, message: String) {
        self.problems.push(Problem {
            path: path.to_string(),
            kind,
            code,
            message,
        });
    }

    fn error(&mut self, code: &'static str, path: &str, message: String) {
        self.add(ProblemKind::Error, code, path, message);
    }

    fn wrong_type(&mut self, path: &str, expected: &str) {
        self.error(
            "AL1044",
            path,
            format!(
                "The value for the manifest property '{path}' is not valid. Expected type: {expected}."
            ),
        );
    }

    fn not_available(&mut self, path: &str, what: &str, versions: &str) {
        let (major, minor) = self.runtime;
        self.error(
            "AL0666",
            path,
            format!(
                "'{what}' is not available in runtime version '{major}.{minor}'. The supported runtime versions are: {versions}."
            ),
        );
    }

    /// Check that `app.json` has the field in this runtime version.
    fn check_names(&mut self, prefix: &str, object: &Map<String, Value>) {
        let parent = without_positions(prefix);
        for name in object.keys() {
            let path = format!("{prefix}{name}");
            let Some(known) = FIELDS
                .iter()
                .find(|field| field.path.strip_prefix(&parent) == Some(name.as_str()))
            else {
                self.error(
                    "AL0124",
                    &path,
                    format!(
                        "The property '{path}' cannot be used in this context. Verify the property is available for the current object type."
                    ),
                );
                continue;
            };
            if self.runtime < known.since {
                let (major, minor) = known.since;
                self.not_available(&path, &path, &format!("'{major}.{minor}' or greater"));
            }
            if let Some(((major, minor), advice)) = known.retired {
                if self.runtime >= (major, minor) {
                    self.add(
                        ProblemKind::Warning,
                        "AL0667",
                        &path,
                        format!(
                            "'{path}' is being deprecated in the versions: '{major}.{minor}' or greater. {advice} This warning will become an error in a future release."
                        ),
                    );
                }
            }
        }
    }

    /// A text value. `None` when it is absent, null or no text.
    fn text_at(&mut self, path: &str, value: Option<&Value>) -> Option<String> {
        match value? {
            Value::Null => None,
            Value::Array(_) | Value::Object(_) => {
                self.wrong_type(path, "String");
                None
            }
            scalar => Some(scalar_text(scalar)),
        }
    }

    fn text(&mut self, object: &Map<String, Value>, name: &str) -> String {
        self.text_at(name, object.get(name)).unwrap_or_default()
    }

    fn boolean_at(&mut self, path: &str, value: Option<&Value>) -> bool {
        let Some(value) = value else {
            return false;
        };
        let read = match value {
            Value::Bool(flag) => Some(*flag),
            Value::Number(number) => number.as_f64().map(|number| number != 0.0),
            Value::String(text) if text.eq_ignore_ascii_case("true") => Some(true),
            Value::String(text) if text.eq_ignore_ascii_case("false") => Some(false),
            _ => None,
        };
        read.unwrap_or_else(|| {
            self.wrong_type(path, "Boolean");
            false
        })
    }

    /// The entries of a list field, or none when it is absent or no list.
    fn entries<'a>(&mut self, object: &'a Map<String, Value>, name: &str) -> &'a [Value] {
        match object.get(name) {
            None => &[],
            Some(Value::Array(entries)) => entries,
            Some(_) => {
                self.wrong_type(name, "array");
                &[]
            }
        }
    }

    /// A list of texts without its empty entries.
    fn texts(&mut self, object: &Map<String, Value>, name: &str) -> Vec<String> {
        self.entries(object, name)
            .iter()
            .enumerate()
            .filter_map(|(at, entry)| self.text_at(&format!("{name}[{at}]"), Some(entry)))
            .filter(|text| !text.is_empty())
            .collect()
    }

    fn declared_texts(&mut self, object: &Map<String, Value>, name: &str) -> Option<Vec<String>> {
        object.contains_key(name).then(|| self.texts(object, name))
    }

    /// An optional object field, with its names checked.
    fn object<'a>(
        &mut self,
        object: &'a Map<String, Value>,
        name: &str,
    ) -> Option<&'a Map<String, Value>> {
        let value = object.get(name)?;
        let Some(inner) = value.as_object() else {
            self.wrong_type(name, "object");
            return None;
        };
        self.check_names(&format!("{name}."), inner);
        Some(inner)
    }

    fn manifest(&mut self, root: &Map<String, Value>) -> AppJson {
        let runtime = self.runtime(root);
        self.check_names("", root);
        let mut app = AppJson {
            id: self.required(root, "id"),
            name: self.required(root, "name"),
            publisher: self.required(root, "publisher"),
            version: self.required(root, "version"),
            brief: self.text(root, "brief"),
            description: self.text(root, "description"),
            privacy_statement: self.http_url(root, "privacyStatement"),
            eula: self.http_url(root, "EULA"),
            help: self.http_url(root, "help"),
            url: self.http_url(root, "url"),
            logo: self.text(root, "logo"),
            screenshots: self.texts(root, "screenshots"),
            platform: self.version(root, "platform"),
            application: self.version(root, "application"),
            test: self.version(root, "test"),
            runtime,
            target: self.target(root),
            show_my_code: self.boolean_at("showMyCode", root.get("showMyCode")),
            propagate_dependencies: self
                .boolean_at("propagateDependencies", root.get("propagateDependencies")),
            features: self.features(root),
            preprocessor_symbols: self.texts(root, "preprocessorSymbols"),
            suppress_warnings: self.texts(root, "suppressWarnings"),
            resource_folders: self.declared_texts(root, "resourceFolders"),
            public_resource_folders: self.declared_texts(root, "publicResourceFolders"),
            ..AppJson::default()
        };
        self.identity(&mut app);
        self.ranges(root, &mut app);
        self.dependencies(root, &mut app);
        self.internals_visible_to(root, &mut app);
        self.alternate_ids(root, &mut app);
        self.help(root, &mut app);
        self.key_vaults(root, &mut app);
        self.application_insights(root, &mut app);

        if let Some(policy) = self.object(root, "resourceExposurePolicy") {
            let mut flag = |name: &str| {
                self.boolean_at(&format!("resourceExposurePolicy.{name}"), policy.get(name))
            };
            app.resource_exposure_policy = ResourceExposurePolicy {
                declared: true,
                allow_debugging: flag("allowDebugging"),
                allow_downloading_source: flag("allowDownloadingSource"),
                include_source_in_symbol_file: flag("includeSourceInSymbolFile"),
                apply_to_dev_extension: flag("applyToDevExtension"),
            };
            if root.contains_key("showMyCode") {
                self.error(
                    "AL1075",
                    "showMyCode",
                    "Both 'showMyCode' and 'resourceExposurePolicy' properties are added. You should use the 'resourceExposurePolicy' property and remove the 'showMyCode' property.".to_string(),
                );
            }
        }
        if let Some(source) = self.object(root, "source") {
            let url = self.text_at("source.repositoryUrl", source.get("repositoryUrl"));
            app.source_repository_url = url.unwrap_or_default();
            self.check_http("source.repositoryUrl", &app.source_repository_url);
            let commit = self.text_at("source.commit", source.get("commit"));
            app.source_commit = commit.unwrap_or_default();
        }
        if let Some(build) = self.object(root, "build") {
            let by = self.text_at("build.by", build.get("by"));
            app.build_by = by.unwrap_or_default();
            let url = self.text_at("build.url", build.get("url"));
            app.build_url = url.unwrap_or_default();
        }
        app
    }

    /// A field that must have text. The empty text stands for a wrong one.
    fn required(&mut self, root: &Map<String, Value>, name: &str) -> String {
        let text = match root.get(name) {
            Some(value) if !value.is_array() && !value.is_object() && !value.is_null() => {
                scalar_text(value)
            }
            _ => String::new(),
        };
        if text.trim().is_empty() {
            self.error(
                "ALN0101",
                name,
                format!("app.json field `{name}` must be a non-empty string"),
            );
        }
        text
    }

    /// The form of the four required fields.
    fn identity(&mut self, app: &mut AppJson) {
        if !app.id.trim().is_empty() {
            match normalized_guid(&app.id).filter(|id| id != EMPTY_GUID) {
                Some(id) => app.id = id,
                None => self.error(
                    "ALN0102",
                    "id",
                    format!("app.json field `id` is not a valid GUID: {}", app.id),
                ),
            }
        }
        for (name, value) in [("name", &app.name), ("publisher", &app.publisher)] {
            if !value.trim().is_empty() && value.trim() != value {
                self.error(
                    "AL1053",
                    name,
                    format!("The value '{value}' is not valid for the manifest property '{name}'."),
                );
            }
        }
        if !app.version.trim().is_empty() {
            match normalized_version(&app.version) {
                Some(version) => app.version = version,
                None => self.version_error("version", &app.version),
            }
        }
    }

    fn version_error(&mut self, path: &str, version: &str) {
        self.error(
            "ALN0103",
            path,
            format!("app.json field `{path}` must contain four numeric components: {version}"),
        );
    }

    fn version(&mut self, root: &Map<String, Value>, name: &str) -> String {
        let version = self.text(root, name);
        if version.is_empty() {
            return version;
        }
        normalized_version(&version).unwrap_or_else(|| {
            self.version_error(name, &version);
            version
        })
    }

    /// `runtime`, read first because it decides which other fields exist.
    fn runtime(&mut self, root: &Map<String, Value>) -> String {
        let mut text = self.text(root, "runtime");
        if text.is_empty() {
            text = DEFAULT_RUNTIME.to_string();
        }
        let latest = (RUNTIME_MINORS.len() as u32, 0);
        self.runtime = latest;
        let number = |part: &str| {
            part.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| part.parse::<u32>().ok())?
        };
        let parts: Vec<Option<u32>> = text.split('.').map(number).collect();
        let [Some(major), Some(minor)] = parts[..] else {
            self.error(
                "ALN0103",
                "runtime",
                format!("app.json field `runtime` is not a valid version: {text}"),
            );
            return text;
        };
        self.runtime = (major, minor);
        let newest_minor = (major as usize)
            .checked_sub(1)
            .and_then(|at| RUNTIME_MINORS.get(at));
        if self.runtime > latest {
            self.add(
                ProblemKind::Warning,
                "ALN0107",
                "runtime",
                format!(
                    "app.json field `runtime` is {text}. The native writer follows the compiler for runtime {DEFAULT_RUNTIME} and does not know what later versions changed."
                ),
            );
        } else if newest_minor.is_none_or(|newest| minor > *newest) {
            self.error(
                "AL1043",
                "runtime",
                format!("The runtime version '{text}' is not supported by the AL compiler."),
            );
        }
        text
    }

    /// `target`. alc builds for Cloud when it does not know the name.
    fn target(&mut self, root: &Map<String, Value>) -> Target {
        let Some(text) = self.text_at("target", root.get("target")) else {
            return Target::Cloud;
        };
        let target = match text.to_ascii_lowercase().as_str() {
            "cloud" => Target::Cloud,
            "onprem" | "1" => Target::OnPrem,
            "extension" | "personalization" | "internal" | "solution" => {
                if self.runtime >= (11, 0) {
                    self.not_available("target", &text, "'1.0' until, but not including '11.0'");
                } else {
                    self.error(
                        "ALN0107",
                        "target",
                        format!(
                            "app.json field `target` is {text}, which the native writer does not support. Use Cloud or OnPrem."
                        ),
                    );
                }
                return Target::Cloud;
            }
            "" => return Target::Cloud,
            _ => {
                self.add(
                    ProblemKind::Warning,
                    "ALN0107",
                    "target",
                    format!(
                        "app.json field `target` is {text}, which is no target. The package is built for Cloud, as alc builds it."
                    ),
                );
                return Target::Cloud;
            }
        };
        if self.runtime < (4, 0) {
            self.not_available("target", target.name(), "'4.0' or greater");
        }
        target
    }

    fn features(&mut self, root: &Map<String, Value>) -> Vec<String> {
        let features = self.texts(root, "features");
        for feature in &features {
            let name = feature.trim().to_uppercase();
            let since = FEATURE_SINCE.iter().find(|(known, _)| *known == name);
            if let Some((_, (major, minor))) = since {
                if self.runtime < (*major, *minor) {
                    let versions = format!("'{major}.{minor}' or greater");
                    self.not_available("features", feature, &versions);
                }
            }
        }
        features
    }

    /// One bound of a range: a whole number, or text that holds one.
    fn bounds(&self, range: &Value) -> Option<(i64, i64)> {
        let bound = |name: &str| {
            let value = range.get(name)?;
            let text = match value {
                Value::Number(_) | Value::String(_) => scalar_text(value),
                _ => return None,
            };
            text.trim().parse::<i32>().ok().map(i64::from)
        };
        Some((bound("from")?, bound("to")?))
    }

    fn ranges(&mut self, root: &Map<String, Value>, app: &mut AppJson) {
        let single = root.get("idRange").filter(|range| !range.is_null());
        if single.is_some() && root.contains_key("idRanges") {
            self.error(
                "AL1048",
                "idRange",
                "Both 'idRange' and 'idRanges' properties are added. You should use the 'idRanges' property and remove the 'idRange' property.".to_string(),
            );
        }
        let listed = match root.get("idRanges") {
            None => &[][..],
            Some(Value::Array(ranges)) => ranges,
            Some(_) => {
                self.error(
                    "ALN0104",
                    "idRanges",
                    "app.json field `idRanges` must be an array".to_string(),
                );
                &[]
            }
        };
        let ranges = listed
            .iter()
            .enumerate()
            .map(|(at, range)| (format!("idRanges[{at}]"), range))
            .chain(single.map(|range| ("idRange".to_string(), range)));
        for (path, range) in ranges {
            if let Some(range) = range.as_object() {
                self.check_names(&format!("{path}."), range);
            }
            match self.bounds(range) {
                Some((from, to)) if 0 < from && from <= to => app.id_ranges.push((from, to)),
                _ => self.error(
                    "ALN0104",
                    &path,
                    format!(
                        "app.json {path} must contain positive integer `from`/`to` values with from <= to"
                    ),
                ),
            }
        }
        for (at, (from, to)) in app.id_ranges.iter().enumerate() {
            for (other_from, other_to) in &app.id_ranges[at + 1..] {
                if from <= other_to && other_from <= to && single.is_none() {
                    self.error(
                        "AL1046",
                        "idRanges",
                        format!(
                            "The application ID ranges [{from}..{to}], [{other_from}..{other_to}] in idRanges are overlapping."
                        ),
                    );
                }
            }
        }
    }

    fn dependencies(&mut self, root: &Map<String, Value>, app: &mut AppJson) {
        let entries = match root.get("dependencies") {
            None => return,
            Some(Value::Array(entries)) => entries,
            Some(_) => {
                return self.error(
                    "ALN0105",
                    "dependencies",
                    "app.json field `dependencies` must be an array".to_string(),
                )
            }
        };
        for (at, entry) in entries.iter().enumerate() {
            let path = format!("dependencies[{at}]");
            let Some(entry) = entry.as_object() else {
                self.error(
                    "ALN0105",
                    &path,
                    format!("app.json {path} must be an object"),
                );
                continue;
            };
            self.check_names(&format!("{path}."), entry);
            let id_name = match entry.contains_key("id") {
                false if entry.contains_key("appId") => "appId",
                _ => "id",
            };
            let [id, name, publisher, version] =
                [id_name, "name", "publisher", "version"].map(|field| {
                    let value = entry
                        .get(field)
                        .filter(|value| !value.is_array() && !value.is_object() && !value.is_null())
                        .map(scalar_text);
                    // alc accepts an empty name here, and needs the field.
                    let named = matches!(field, "name" | "publisher");
                    let expected = match &value {
                        Some(_) if named => None,
                        Some(text) if !text.trim().is_empty() => None,
                        _ if named => Some("a string"),
                        _ => Some("a non-empty string"),
                    };
                    if let Some(expected) = expected {
                        self.error(
                            "ALN0105",
                            &format!("{path}.{field}"),
                            format!("app.json {path}.{field} must be {expected}"),
                        );
                    }
                    value.unwrap_or_default()
                });
            let mut dependency = Dependency {
                id,
                name,
                publisher,
                version,
            };
            if !dependency.id.trim().is_empty() {
                match normalized_guid(&dependency.id).filter(|id| id != EMPTY_GUID) {
                    Some(id) => dependency.id = id,
                    None => self.error(
                        "ALN0105",
                        &format!("{path}.{id_name}"),
                        format!(
                            "app.json {path}.{id_name} is not a valid GUID: {}",
                            dependency.id
                        ),
                    ),
                }
            }
            if !dependency.version.trim().is_empty() {
                match normalized_version(&dependency.version) {
                    Some(version) => dependency.version = version,
                    None => self.error(
                        "ALN0105",
                        &format!("{path}.version"),
                        format!(
                            "app.json {path}.version must contain four numeric components: {}",
                            dependency.version
                        ),
                    ),
                }
            }
            if !app.id.is_empty() && dependency.id == app.id {
                self.error(
                    "AL1152",
                    &path,
                    format!(
                        "app.json {path}: Dependency with ID '{}' matches the current application ID. Remove this dependency from the application manifest.",
                        app.id
                    ),
                );
            }
            self.repeated_dependency(&path, &dependency, &app.dependencies);
            app.dependencies.push(dependency);
        }
    }

    /// alc refuses two dependencies that share the ID, and two that share both
    /// the publisher and the name.
    fn repeated_dependency(&mut self, path: &str, dependency: &Dependency, seen: &[Dependency]) {
        let same = |a: &str, b: &str| !a.is_empty() && a.eq_ignore_ascii_case(b);
        if seen.iter().any(|other| same(&other.id, &dependency.id)) {
            self.error(
                "ALN0106",
                path,
                format!(
                    "app.json declares dependency id {} more than once",
                    dependency.id
                ),
            );
        } else if seen.iter().any(|other| {
            same(&other.name, &dependency.name) && same(&other.publisher, &dependency.publisher)
        }) {
            self.error(
                "AL1066",
                path,
                format!(
                    "app.json {path}: Duplicate package dependency with application ID '{}', publisher '{}', and name '{}'. Remove duplicate dependencies in the application manifest.",
                    dependency.id, dependency.publisher, dependency.name
                ),
            );
        }
    }

    fn guid_error(&mut self, path: &str, value: &str) {
        self.error(
            "AL1040",
            path,
            format!("The value '{value}' of the manifest property '{path}' is not a GUID."),
        );
    }

    fn internals_visible_to(&mut self, root: &Map<String, Value>, app: &mut AppJson) {
        for (at, entry) in self.entries(root, "internalsVisibleTo").iter().enumerate() {
            let path = format!("internalsVisibleTo[{at}]");
            let Some(entry) = entry.as_object() else {
                self.wrong_type(&path, "object");
                continue;
            };
            self.check_names(&format!("{path}."), entry);
            let id_name = match entry.contains_key("id") {
                false if entry.contains_key("appId") => "appId",
                _ => "id",
            };
            let [id, name, publisher] = [id_name, "name", "publisher"]
                .map(|field| self.text_at(&format!("{path}.{field}"), entry.get(field)));
            let (Some(id), Some(name), Some(publisher)) = (id, name, publisher) else {
                self.error(
                    "AL1057",
                    &path,
                    format!(
                        "app.json {path}: The module specification is not valid. One or more of the required attributes: 'publisher', 'name', and 'id' are either missing or not valid."
                    ),
                );
                continue;
            };
            match normalized_guid(&id).filter(|id| id != EMPTY_GUID) {
                Some(id) => app.internals_visible_to.push(InternalsVisibleTo {
                    id,
                    name,
                    publisher,
                }),
                None => self.guid_error(&format!("{path}.{id_name}"), &id),
            }
        }
    }

    fn alternate_ids(&mut self, root: &Map<String, Value>, app: &mut AppJson) {
        if !self.entries(root, "alternateIds").is_empty() && app.target != Target::OnPrem {
            self.error(
                "AL1082",
                "alternateIds",
                "The manifest property 'alternateIds' is only available for Target 'OnPrem'."
                    .to_string(),
            );
        }
        // The entries were counted above, so a wrong type is reported once.
        let Some(Value::Array(entries)) = root.get("alternateIds") else {
            return;
        };
        for (at, entry) in entries.iter().enumerate() {
            let path = format!("alternateIds[{at}]");
            let Some(text) = self.text_at(&path, Some(entry)) else {
                continue;
            };
            match normalized_guid(&text) {
                Some(id) => app.alternate_ids.push(id),
                None => self.guid_error(&path, &text),
            }
        }
    }

    /// Space around the address is accepted, as `System.Uri` accepts it.
    fn check_http(&mut self, path: &str, url: &str) {
        let address = url.trim();
        let http = ["http://", "https://"].iter().any(|scheme| {
            address
                .get(..scheme.len())
                .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
                && address.len() > scheme.len()
        });
        if !url.is_empty() && !http {
            self.error(
                "AL1150",
                path,
                format!(
                    "The link in parameter '{path}' ({url}) is not valid. The URL must start with either 'http://' or 'https://', for example http://www.contoso.com."
                ),
            );
        }
    }

    fn http_url(&mut self, root: &Map<String, Value>, name: &str) -> String {
        let url = self.text(root, name);
        self.check_http(name, &url);
        url
    }

    fn empty_value(&mut self, path: &str) {
        self.error(
            "AL0436",
            path,
            format!("The value of the property '{path}' cannot be empty."),
        );
    }

    /// The help addresses and the locales that fill their `{0}`.
    fn help(&mut self, root: &Map<String, Value>, app: &mut AppJson) {
        app.supported_locales = self.texts(root, "supportedLocales");
        if matches!(root.get("supportedLocales"), Some(Value::Array(list)) if list.is_empty()) {
            self.empty_value("supportedLocales");
        }
        for (at, locale) in app.supported_locales.iter().enumerate() {
            if app.supported_locales[..at]
                .iter()
                .any(|other| other.eq_ignore_ascii_case(locale))
            {
                self.error(
                    "AL1037",
                    "supportedLocales",
                    format!("The locale '{locale}' in supportedLocales is already defined."),
                );
            }
        }
        let no_locales = app.supported_locales.is_empty();
        for name in ["helpBaseUrl", "contextSensitiveHelpUrl"] {
            let Some(url) = self.text_at(name, root.get(name)) else {
                continue;
            };
            self.check_http(name, &url);
            let has_place = url.contains("{0}");
            if url.is_empty() {
                self.empty_value(name);
            } else if name == "helpBaseUrl" && !has_place {
                self.error(
                    "AL1034",
                    name,
                    format!(
                        "The link '{url}' in {name} must contain a placeholder with value 0 for the user locale."
                    ),
                );
            }
            if no_locales && name == "helpBaseUrl" {
                self.error(
                    "AL1035",
                    name,
                    "The manifest properties 'helpBaseUrl' and 'supportedLocales' must both be specified and have values.".to_string(),
                );
            } else if no_locales && has_place {
                self.error(
                    "AL0512",
                    name,
                    format!(
                        "The manifest should define the 'supportedLocales' manifest property in order to use a placeholder in the '{name}' property."
                    ),
                );
            }
            match name {
                "helpBaseUrl" => app.help_base_url = url,
                _ => app.context_sensitive_help_url = url,
            }
        }
    }

    fn key_vaults(&mut self, root: &Map<String, Value>, app: &mut AppJson) {
        let path = "keyVaultUrls";
        app.key_vault_urls = self.texts(root, path);
        if app.key_vault_urls.len() > 2 {
            self.error(
                "AL1062",
                path,
                "Too many key vault URLs specified in keyVaultUrls.".to_string(),
            );
        }
        for url in &app.key_vault_urls {
            let lower = url.trim().to_ascii_lowercase();
            let rest = lower.strip_prefix("https://").unwrap_or_default();
            let (host, tail) = rest.split_at(rest.find(['/', '?']).unwrap_or(rest.len()));
            if !host.ends_with(".vault.azure.net") {
                self.error(
                    "AL1064",
                    path,
                    format!(
                        "The URL '{url}' in keyVaultUrls is not a valid Azure key vault URL. A valid key vault URL must use HTTPS and point to the Azure key vault domain."
                    ),
                );
            } else if !tail.trim_start_matches('/').is_empty() {
                self.error(
                    "AL1065",
                    path,
                    format!(
                        "The URL '{url}' in keyVaultUrls should not have a path or query string."
                    ),
                );
            }
        }
    }

    fn application_insights(&mut self, root: &Map<String, Value>, app: &mut AppJson) {
        let path = "applicationInsightsKey";
        if let Some(key) = self.text_at(path, root.get(path)) {
            match normalized_guid(&key) {
                Some(id) if id != EMPTY_GUID => app.application_insights_key = id,
                Some(_) => {}
                None => self.guid_error(path, &key),
            }
        }
        let connection = self.text(root, "applicationInsightsConnectionString");
        if !connection.trim().is_empty() {
            app.application_insights_connection_string = connection;
            if !app.application_insights_key.is_empty() {
                self.error(
                    "AL1074",
                    path,
                    "Both 'applicationInsightsKey' and 'applicationInsightsConnectionString' are added. You should use the 'applicationInsightsConnectionString' property and remove the 'applicationInsightsKey' property.".to_string(),
                );
            }
        }
    }
}

/// `dependencies[0].id` as `dependencies.id`.
fn without_positions(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    let mut inside = false;
    for c in path.chars() {
        match c {
            '[' => inside = true,
            ']' => inside = false,
            _ if !inside => out.push(c),
            _ => {}
        }
    }
    out
}

/// The text Newtonsoft converts a scalar to. alc writes a space for a
/// non-breaking space.
fn scalar_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.replace('\u{a0}', " "),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(number) if number.is_f64() => number.as_f64().unwrap_or_default().to_string(),
        other => other.to_string(),
    }
}

/// A version of four numeric parts without leading zeros, as alc writes it.
/// Each part has the range of a .NET `Version` part.
fn normalized_version(value: &str) -> Option<String> {
    let parts = value
        .split('.')
        .map(|part| {
            part.bytes()
                .all(|byte| byte.is_ascii_digit())
                .then(|| part.parse::<i32>().ok())?
                .map(|number| number.to_string())
        })
        .collect::<Option<Vec<_>>>()?;
    (parts.len() == 4).then(|| parts.join("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn guid_notations_give_one_form() {
        let expected = Some("10000000-1111-2222-3333-1234567890ab".to_string());
        for text in [
            "10000000-1111-2222-3333-1234567890AB",
            "{10000000-1111-2222-3333-1234567890ab}",
            "100000001111222233331234567890AB",
        ] {
            assert_eq!(normalized_guid(text), expected, "{text}");
        }
        for text in [
            "",
            "x",
            "{100000001111222233331234567890AB}",
            "10000000-1111-2222-3333-1234567890AB}",
            "1000000-01111-2222-3333-1234567890AB",
            "10000000-1111-2222-3333-1234567890ég",
        ] {
            assert_eq!(normalized_guid(text), None, "{text}");
        }
    }

    #[test]
    fn a_wrong_field_does_not_take_the_others_with_it() {
        let (app, problems) = AppJson::read(&json!({
            "id": "10000000-1111-2222-3333-1234567890AB",
            "features": "TranslationFile",
            "preprocessorSymbols": ["CLEAN", null, "", 25],
            "idRanges": [{"from": 50100, "to": 50149}, {"from": 1, "to": "x"}]
        }));
        assert_eq!(app.id, "10000000-1111-2222-3333-1234567890ab");
        assert_eq!(app.preprocessor_symbols, ["CLEAN", "25"]);
        assert_eq!(app.id_ranges, [(50100, 50149)]);
        assert_eq!(app.runtime, "18.0");
        let paths: Vec<&str> = problems.iter().map(|p| p.path.as_str()).collect();
        assert_eq!(
            paths,
            ["name", "publisher", "version", "features", "idRanges[1]"]
        );
    }

    /// alc finds the package by its ID and accepts the empty name.
    #[test]
    fn a_dependency_may_have_an_empty_name() {
        let id = "20000000-1111-2222-3333-1234567890ab";
        let (app, problems) = AppJson::read(&json!({
            "dependencies": [{"id": id, "name": "", "publisher": "P", "version": "01.0.0.0"}]
        }));
        assert_eq!(app.dependencies[0].id, id);
        assert_eq!(app.dependencies[0].version, "1.0.0.0");
        assert!(problems.iter().all(|p| !p.path.starts_with("dependencies")));
    }

    #[test]
    fn a_manifest_that_is_no_object_is_a_problem() {
        for value in [json!([]), json!("x"), json!(null)] {
            let (_, problems) = AppJson::read(&value);
            assert_eq!(problems.len(), 1, "{value}");
            assert_eq!(problems[0].code, "AL1044");
        }
    }

    #[test]
    fn each_released_runtime_is_accepted_and_the_next_minor_is_not() {
        for (at, minor) in RUNTIME_MINORS.iter().enumerate() {
            let major = at + 1;
            let refused = |runtime: String| {
                AppJson::read(&json!({ "runtime": runtime }))
                    .1
                    .iter()
                    .any(|p| p.path == "runtime" && p.kind == ProblemKind::Error)
            };
            assert!(!refused(format!("{major}.{minor}")), "{major}.{minor}");
            assert_eq!(
                refused(format!("{major}.{}", minor + 1)),
                major < RUNTIME_MINORS.len(),
                "{major}.{}",
                minor + 1
            );
        }
        let (app, problems) = AppJson::read(&json!({ "runtime": "19.0" }));
        assert_eq!(app.runtime, "19.0");
        assert!(problems
            .iter()
            .any(|p| p.path == "runtime" && p.kind == ProblemKind::Warning));
    }

    /// What a manifest read gives for each way a file meets a 96 byte cap.
    /// The growth case links `app.json` to `/proc/self/status`, a regular
    /// file whose size reads as 0 and whose text is longer than the cap, so
    /// only the limit on the read itself refuses it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_manifest_read_keeps_to_a_small_cap() {
        use std::sync::mpsc;
        use std::time::Duration;

        enum Shape {
            Bytes(u64),
            GrowsAfterOpen,
            Fifo,
        }
        const CAP: u64 = 96;
        let manifest = r#"{"id":"x","name":"Capped","publisher":"P","version":"1.0.0.0"}"#;
        let cases = [
            ("under the cap", Shape::Bytes(CAP - 1), None),
            ("at the cap", Shape::Bytes(CAP), None),
            (
                "one over",
                Shape::Bytes(CAP + 1),
                Some("larger than 96 bytes"),
            ),
            (
                "growth after open",
                Shape::GrowsAfterOpen,
                Some("larger than 96 bytes"),
            ),
            ("a FIFO", Shape::Fifo, Some("not a regular file")),
        ];
        for (label, shape, refusal) in cases {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("app.json");
            match shape {
                Shape::Bytes(length) => {
                    let spaces = " ".repeat(length as usize - manifest.len());
                    std::fs::write(&path, format!("{manifest}{spaces}")).unwrap();
                }
                Shape::GrowsAfterOpen => {
                    std::os::unix::fs::symlink("/proc/self/status", &path).unwrap();
                }
                Shape::Fifo => {
                    let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
                    // Safety: `name` is a NUL terminated path.
                    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                }
            }
            let root = dir.path().to_path_buf();
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = sender.send(AppJson::load_capped(&root, CAP));
            });
            let result = receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|_| panic!("{label}: the read waited"));
            match refusal {
                None => {
                    let (app, _) = result.unwrap_or_else(|error| panic!("{label}: {error}"));
                    assert_eq!(app.name, "Capped", "{label}");
                }
                Some(reason) => {
                    let error = result.err().unwrap_or_else(|| panic!("{label}: loaded"));
                    assert!(error.contains(reason), "{label}: {error}");
                    assert!(error.contains("Failed to read"), "{label}: {error}");
                    assert!(
                        error.contains(&path.display().to_string()),
                        "{label}: {error}"
                    );
                }
            }
        }
    }
}
