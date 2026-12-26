//! Disk cache for builtins and error codes.
//!
//! Keyed by AL toolchain version. Builtins extraction takes ~500ms via .NET;
//! with the cache it's <1ms from disk.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use tracing::{debug, info, warn};

use super::{BuiltinType, ErrorCodeInfo};

/// Maximum length for the version-derived portion of a cache filename.
/// Real AL toolchain versions are <20 chars (e.g. "17.0.34.45391"); 64 is
/// well past anything legitimate while keeping the filename well within the
/// OS NAME_MAX (typically 255). A pathological caller passing a multi-KB
/// "version" string could otherwise build a filename the OS rejects.
const MAX_SANITIZED_VERSION_LEN: usize = 64;
/// Version 3 distinguishes static and instance methods and includes
/// compiler system options and generic collections.
const CACHE_SCHEMA_VERSION: u32 = 3;
const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
static TEMP_FILE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CacheEnvelope<T> {
    schema_version: u32,
    toolchain_version: String,
    kind: String,
    data: T,
}

/// Sanitize a version string for use as part of a file name.
///
/// Replaces any character that is not an ASCII alphanumeric or `.` with `_`,
/// then truncates at `MAX_SANITIZED_VERSION_LEN` so the resulting filename
/// cannot exceed the OS limit.
fn sanitize_version(v: &str) -> String {
    let mut s: String = v
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if s.len() > MAX_SANITIZED_VERSION_LEN {
        s.truncate(MAX_SANITIZED_VERSION_LEN);
    }
    s
}

fn cache_dir() -> PathBuf {
    let root = al_types::cache_root().unwrap_or_else(|| {
        // If the platform exposes no per-user cache location, use a
        // process-private temp directory rather than a predictable shared
        // `/tmp/al-lsp` path that another user could pre-create or symlink.
        std::env::temp_dir().join(format!("al-lsp-{}", std::process::id()))
    });
    root.join("semantic")
}

fn read_cache<T: DeserializeOwned>(version: &str, name: &str) -> Option<T> {
    let safe_version = sanitize_version(version);
    let path = cache_dir().join(format!("{name}-{safe_version}.json"));
    let json = match std::fs::metadata(&path) {
        Ok(metadata) if metadata.len() > MAX_CACHE_BYTES => {
            warn!(path = %path.display(), bytes = metadata.len(), "Oversized {name} cache, will regenerate");
            let _ = std::fs::remove_file(&path);
            return None;
        }
        Ok(_) => std::fs::read_to_string(&path),
        Err(_) => return None,
    };
    match json {
        Ok(json) => match serde_json::from_str::<CacheEnvelope<T>>(&json) {
            Ok(envelope)
                if envelope.schema_version == CACHE_SCHEMA_VERSION
                    && envelope.toolchain_version == version
                    && envelope.kind == name =>
            {
                debug!(version, path = %path.display(), "Loaded {name} from cache");
                Some(envelope.data)
            }
            Ok(_) => {
                warn!(path = %path.display(), "Stale or mismatched {name} cache, will regenerate");
                let _ = std::fs::remove_file(&path);
                None
            }
            Err(e) => {
                warn!(error = %e, path = %path.display(), "Corrupt {name} cache, will regenerate");
                let _ = std::fs::remove_file(&path);
                None
            }
        },
        Err(_) => None,
    }
}

fn write_cache<T: Serialize + ?Sized>(version: &str, name: &str, data: &T, count: usize) {
    let safe_version = sanitize_version(version);
    let dir = cache_dir();
    // On Unix, create with 0o700 (owner-only) to mirror the crate::symbols cache:
    // semantic results may include error messages with file paths from the
    // workspace, which are minor information leaks if world-readable.
    #[cfg(unix)]
    let dir_create = {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
    };
    #[cfg(not(unix))]
    let dir_create = std::fs::create_dir_all(&dir);
    if let Err(e) = dir_create {
        warn!(error = %e, "Failed to create cache directory");
        return;
    }
    #[cfg(unix)]
    if let Err(e) =
        std::fs::set_permissions(&dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))
    {
        warn!(error = %e, "Failed to restrict cache directory permissions");
        return;
    }

    let path = dir.join(format!("{name}-{safe_version}.json"));
    let envelope = CacheEnvelope {
        schema_version: CACHE_SCHEMA_VERSION,
        toolchain_version: version.to_string(),
        kind: name.to_string(),
        data,
    };
    match serde_json::to_vec(&envelope) {
        Ok(json) => {
            // Write to a tmp file then atomically rename so concurrent readers
            // never see a partial JSON document (e.g. process killed mid-write).
            let sequence = TEMP_FILE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let tmp_path =
                path.with_extension(format!("json.{}.{}.tmp", std::process::id(), sequence));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let write_result = options.open(&tmp_path).and_then(|mut file| {
                file.write_all(&json)?;
                file.sync_all()
            });
            if let Err(e) = write_result {
                warn!(error = %e, "Failed to write {name} cache (tmp)");
                let _ = std::fs::remove_file(&tmp_path);
                return;
            }
            if let Err(e) = std::fs::rename(&tmp_path, &path) {
                warn!(error = %e, "Failed to rename {name} cache into place");
                let _ = std::fs::remove_file(&tmp_path);
                return;
            }
            info!(version, entries = count, "Cached {name} to disk");
        }
        Err(e) => warn!(error = %e, "Failed to serialize {name} for cache"),
    }
}

pub fn read_builtins(version: &str) -> Option<Vec<BuiltinType>> {
    if let Some(types) = read_cache::<Vec<BuiltinType>>(version, "builtins") {
        match super::bridge::validate_builtins(&types) {
            Ok(()) => return Some(types),
            Err(error) => warn!(%error, "Ignoring invalid built-in cache"),
        }
    }
    bundled_builtins(version)
}

/// The first hover must not queue behind a project compilation on a fresh
/// install. The compiler used to generate the property catalog also exports
/// its type signatures. Other toolchains keep using their own live metadata.
fn bundled_builtins(version: &str) -> Option<Vec<BuiltinType>> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Catalog {
        toolchain_version: String,
        types: Vec<BuiltinType>,
    }
    const CATALOG: &[u8] = include_bytes!("../data/builtin_types.json");
    let catalog: Catalog = serde_json::from_slice(CATALOG).ok()?;
    // The extension and .NET tool use different package version schemes.
    // Fresh exports of these two builds match byte for byte except for the
    // version label. Scope this exception to both exact builds so moving the
    // catalog pin cannot silently opt a new compiler into old signatures.
    let same_export = matches!(
        (catalog.toolchain_version.as_str(), version),
        ("18.1.2842859", "18.1.43.24897")
    );
    if version != catalog.toolchain_version && !same_export {
        return None;
    }
    super::bridge::validate_builtins(&catalog.types).ok()?;
    Some(catalog.types)
}

pub fn write_builtins(version: &str, types: &[BuiltinType]) {
    write_cache(version, "builtins", types, types.len());
}

/// The cached error codes of `version`. None with `AL_ERROR_CODES_LIVE` set,
/// so the catalog is read from the compiler again.
pub fn read_error_codes(version: &str) -> Option<Vec<ErrorCodeInfo>> {
    if std::env::var_os("AL_ERROR_CODES_LIVE").is_some() {
        return None;
    }
    let codes: Vec<ErrorCodeInfo> = read_cache(version, "error_codes")?;
    if let Err(error) = super::bridge::validate_error_codes(&codes) {
        warn!(%error, "Invalid error-code cache, will regenerate");
        return None;
    }
    Some(codes)
}

pub fn write_error_codes(version: &str, codes: &[ErrorCodeInfo]) {
    write_cache(version, "error_codes", codes, codes.len());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BuiltinMethod;

    #[test]
    fn bundled_signatures_are_only_used_for_verified_toolchains() {
        let metadata: serde_json::Value =
            serde_json::from_slice(include_bytes!("../data/builtin_types.json")).unwrap();
        let pinned = metadata["toolchainVersion"].as_str().unwrap();
        assert!(!pinned.is_empty() && pinned != "unknown");
        assert!(bundled_builtins(&format!("{pinned}.1")).is_none());
        assert!(bundled_builtins("18.1.43.24898").is_none());
        assert!(bundled_builtins("unknown").is_none());
        let types = bundled_builtins(pinned).expect("bundled types");
        if pinned == "18.1.2842859" {
            let dotnet = bundled_builtins("18.1.43.24897").expect("verified .NET tool");
            assert_eq!(serde_json::to_value(dotnet).unwrap(), metadata["types"]);
        }
        assert!(types.len() > 100);
        let record = types.iter().find(|ty| ty.name == "TableClass").unwrap();
        assert!(record.methods.iter().any(|method| {
            method.name == "TestField" && !method.is_static && !method.parameters.is_empty()
        }));
        let text = types.iter().find(|ty| ty.name == "TextClass").unwrap();
        assert!(text
            .methods
            .iter()
            .any(|method| method.name == "CopyStr" && method.is_static));
    }

    #[test]
    fn test_builtins_cache_roundtrip() {
        let types = vec![BuiltinType {
            name: "Text".to_string(),
            methods: vec![BuiltinMethod {
                is_static: false,
                name: "StrLen".to_string(),
                parameters: vec![],
                return_type: Some("Integer".to_string()),
                documentation: "Returns length".to_string(),
            }],
            enum_values: vec![],
        }];

        let version = "test-roundtrip-001";
        write_builtins(version, &types);
        let loaded = read_builtins(version);
        assert!(loaded.is_some());
        let loaded = loaded.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "Text");
        assert_eq!(loaded[0].methods[0].name, "StrLen");

        let path = cache_dir().join(format!("builtins-{version}.json"));
        let _ = std::fs::remove_file(path);
    }

    /// Version 1 stored an empty text for every code.
    #[test]
    fn an_error_code_cache_of_schema_1_is_read_again() {
        let version = "test.error.codes.schema.1";
        let path = cache_dir().join(format!("error_codes-{version}.json"));
        std::fs::create_dir_all(cache_dir()).unwrap();
        let old = serde_json::json!({
            "schemaVersion": 1,
            "toolchainVersion": version,
            "kind": "error_codes",
            "data": [{"code": "AL0122", "message": "", "severity": "error"}],
        });
        std::fs::write(&path, old.to_string()).unwrap();
        assert!(read_error_codes(version).is_none());
        assert!(!path.exists(), "the old file is removed");

        let blank = [ErrorCodeInfo {
            code: "AL0122".to_string(),
            message: " ".to_string(),
            severity: "error".to_string(),
        }];
        write_error_codes(version, &blank);
        assert!(
            read_error_codes(version).is_none(),
            "a blank text is refused"
        );

        let codes = [ErrorCodeInfo {
            code: "AL0122".to_string(),
            message: "Cannot implicitly convert type '{0}' to '{1}'.".to_string(),
            severity: "error".to_string(),
        }];
        write_error_codes(version, &codes);
        let read = read_error_codes(version).expect("the new file is read");
        assert_eq!(read[0].message, codes[0].message);
        assert_eq!(read[0].severity, "error");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sanitize_version_replaces_unsafe_chars() {
        assert_eq!(sanitize_version("17.0.34.45391"), "17.0.34.45391");
        assert_eq!(sanitize_version("v17.0/beta"), "v17.0_beta");
        assert_eq!(sanitize_version("../etc/passwd"), ".._etc_passwd");
        assert_eq!(sanitize_version("v🙂1.0"), "v_1.0");
    }

    #[test]
    fn sanitize_version_truncates_to_cap() {
        // A pathological multi-KB "version" must not produce a multi-KB
        // filename that the OS would reject.
        let huge: String = "a".repeat(10_000);
        let sanitized = sanitize_version(&huge);
        assert_eq!(sanitized.len(), MAX_SANITIZED_VERSION_LEN);
        assert!(sanitized.chars().all(|c| c == 'a'));
    }

    #[test]
    fn sanitized_filename_collision_never_returns_wrong_toolchain_data() {
        let first_version = "collision/version";
        let second_version = "collision_version";
        assert_eq!(
            sanitize_version(first_version),
            sanitize_version(second_version),
            "test versions must exercise the same cache filename"
        );

        let types = vec![BuiltinType {
            name: "Text".to_string(),
            methods: Vec::new(),
            enum_values: Vec::new(),
        }];
        write_builtins(first_version, &types);
        assert!(
            read_builtins(second_version).is_none(),
            "the envelope must reject data written for a different raw version"
        );

        let path = cache_dir().join(format!("builtins-{}.json", sanitize_version(first_version)));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn test_error_codes_cache_roundtrip() {
        let codes = vec![ErrorCodeInfo {
            code: "AL0001".to_string(),
            message: "Syntax error".to_string(),
            severity: "Error".to_string(),
        }];

        let version = "test-roundtrip-002";
        write_error_codes(version, &codes);
        let loaded = read_error_codes(version);
        assert!(loaded.is_some());
        let loaded = loaded.unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].code, "AL0001");

        let path = cache_dir().join(format!("error_codes-{version}.json"));
        let _ = std::fs::remove_file(path);
    }
}
