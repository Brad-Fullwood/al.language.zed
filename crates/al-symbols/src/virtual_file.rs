use al_syntax::IdentifierText;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use super::model::SymbolEntry;
use super::source_availability::{classify_metadata, SourceAvailability};
use super::source_index;
use super::source_index::{is_ident_char, is_ident_start, parse_quoted_ident};

const VIRTUAL_FILE_CACHE_VERSION: &[u8] = b"al-virtual-source-v2";

pub fn cache_dir() -> PathBuf {
    al_types::cache_root_or_tmp().join("symbols")
}

/// Tries to extract source from the .app ZIP archive first.
/// If no source is available, renders a complete outline from symbol metadata
/// with full procedure signatures, fields, keys, enum values, and attributes.
pub fn get_or_create(entry: &SymbolEntry, app_path: Option<&Path>) -> std::io::Result<PathBuf> {
    get_or_create_with_availability(entry, app_path).map(|materialized| materialized.path)
}

/// A virtual source file plus the representation that was actually written.
#[derive(Debug, Clone)]
pub struct MaterializedSource {
    pub path: PathBuf,
    pub availability: SourceAvailability,
}

/// Materialize package navigation and report the representation actually
/// present in the returned file.
///
/// This differs from package-level availability hints: a package that
/// legitimately has no matching embedded source is rendered from metadata,
/// while extraction failures are returned to the caller. A changed,
/// unreadable, malformed, or over-limit package must not be misreported as a
/// source-less package or cached as an outline.
pub fn get_or_create_with_availability(
    entry: &SymbolEntry,
    app_path: Option<&Path>,
) -> std::io::Result<MaterializedSource> {
    let cache_root = cache_dir();
    let pkg_dir = cache_root.join(sanitize_filename(&entry.package));
    // Backstop for the sanitizer, which already removes separators and `..`.
    if !pkg_dir.starts_with(&cache_root) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "package directory escapes the symbol cache: {}",
                entry.package
            ),
        ));
    }
    let file_path = pkg_dir.join(cache_filename(entry, app_path));

    create_private_dir(&cache_root)?;

    // The settings file only makes the editor mark generated files read only.
    // A hand edit that left it malformed is not a reason to refuse every
    // package navigation, and overwriting someone's file is worse.
    if let Err(error) = ensure_readonly_settings(&cache_root) {
        tracing::warn!(
            path = %cache_root.join(".zed").join("settings.json").display(),
            %error,
            "leaving the virtual-source editor settings alone; generated files stay writable"
        );
    }

    create_private_dir(&pkg_dir)?;

    // Package identity and symbol metadata are part of the filename, so a
    // package replacement cannot reuse a stale object's virtual file even when
    // the replacement has an older timestamp. A binary update can still change
    // extraction or rendering logic without changing either input.
    if let Ok(cache_mtime) = fs::metadata(&file_path).and_then(|m| m.modified()) {
        if self_exe_mtime().is_some_and(|t| t > cache_mtime) {
            remove_readonly_file_if_exists(&file_path)?;
        }
    }

    // Two attempts: the background sweep deletes cached `.al` files older than
    // 30 days, so a request that reuses an existing file can find it gone
    // between the existence check and the read that follows. A second pass
    // regenerates it instead of failing the navigation.
    let mut attempt = 0;
    let availability = loop {
        attempt += 1;
        if !file_path.is_file() {
            write_virtual_file(entry, app_path, &file_path)?;
        }
        simulate_sweep_for_test(&file_path);

        match enforce_readonly(&file_path).and_then(|()| materialized_availability(&file_path)) {
            Ok(availability) => break availability,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && attempt == 1 => continue,
            Err(error) => return Err(error),
        }
    };

    // Sweep the cache only after this request's file is safely in place, so the
    // background GC can never race the create/write above (an empty, freshly
    // created package dir being removed out from under the writer).
    gc_cache_once(&cache_root);

    Ok(MaterializedSource {
        path: file_path,
        availability,
    })
}

/// Generate the virtual source and publish it by rename.
///
/// Writing the final path directly let a concurrent navigation request read a
/// half-written AL file.
fn write_virtual_file(
    entry: &SymbolEntry,
    app_path: Option<&Path>,
    file_path: &Path,
) -> std::io::Result<()> {
    let extracted = match app_path {
        Some(path) => extract_source_from_app(path, entry)?,
        None => None,
    };
    let source = match extracted {
        Some(source) => source,
        None => match classify_metadata(entry) {
            SourceAvailability::GeneratedOutline => render_outline_with_note(entry),
            SourceAvailability::MetadataOnly => render_metadata_only_with_note(entry),
            SourceAvailability::WorkspaceSource | SourceAvailability::EmbeddedSource => {
                render_outline_with_note(entry)
            }
        },
    };
    let tmp_path = crate::temp_path::beside(file_path, "symbol.al");
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(source.as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&tmp_path);
        return Err(error);
    }
    if let Err(error) = fs::rename(&tmp_path, file_path) {
        // On Windows rename does not replace an existing destination. If a
        // racing writer won, its complete file is equally valid.
        let _ = fs::remove_file(&tmp_path);
        if !file_path.is_file() {
            return Err(error);
        }
    }
    Ok(())
}

/// Stands in for the background sweep deleting a cache entry at the worst
/// moment, which is otherwise a timing window a test cannot hit.
#[cfg(test)]
pub(crate) static SWEEP_BEFORE_READ: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
fn simulate_sweep_for_test(file_path: &Path) {
    if SWEEP_BEFORE_READ.swap(false, std::sync::atomic::Ordering::SeqCst) {
        let _ = remove_readonly_file_if_exists(file_path);
    }
}

#[cfg(not(test))]
fn simulate_sweep_for_test(_file_path: &Path) {}

fn materialized_availability(path: &Path) -> std::io::Result<SourceAvailability> {
    let mut file = fs::File::open(path)?;
    let prefix_len = OUTLINE_NOTE.len().max(METADATA_ONLY_NOTE.len());
    let mut prefix = vec![0; prefix_len];
    let read = file.read(&mut prefix)?;
    prefix.truncate(read);
    if prefix.starts_with(METADATA_ONLY_NOTE.as_bytes()) {
        Ok(SourceAvailability::MetadataOnly)
    } else if prefix.starts_with(OUTLINE_NOTE.as_bytes()) {
        Ok(SourceAvailability::GeneratedOutline)
    } else {
        Ok(SourceAvailability::EmbeddedSource)
    }
}

/// mtime of the running al-lsp executable, computed once. Cache entries older
/// than the binary are regenerated so a rebuilt server's symbol-source output
/// supersedes the previous build's (see `get_or_create`).
fn self_exe_mtime() -> Option<std::time::SystemTime> {
    use std::sync::OnceLock;
    static MTIME: OnceLock<Option<std::time::SystemTime>> = OnceLock::new();
    *MTIME.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| fs::metadata(p).ok())
            .and_then(|m| m.modified().ok())
    })
}

/// GC bound: cached virtual files whose mtime is older than this are deleted.
/// The cache filename embeds package mtime/size and symbol metadata, so every
/// package update mints a new file and the old hash-named files would
/// otherwise accumulate forever. A deleted entry is regenerated on demand.
const MAX_VIRTUAL_FILE_AGE: std::time::Duration = std::time::Duration::from_secs(30 * 24 * 60 * 60);

/// Run [`gc_cache`] at most once per process, best-effort.
///
/// The sweep is dispatched to a detached background thread: it walks every
/// package directory under the cache root with a `stat` per entry, and the
/// caller is on the latency path of a user's "go to definition" into package
/// source. Nothing waits on the result — every deleted entry is regenerated on
/// demand, so a sweep that is still running (or never finishes because the
/// process exits first) is harmless.
///
/// The `GC_RAN` guard is claimed on the *calling* thread, so concurrent
/// callers still spawn at most one sweep. Tests exercise [`gc_cache`] directly
/// rather than going through this wrapper.
fn gc_cache_once(cache_root: &Path) {
    static GC_RAN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if GC_RAN.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    let cache_root = cache_root.to_path_buf();
    if let Err(error) = std::thread::Builder::new()
        .name("al-virtual-file-gc".into())
        .spawn(move || gc_cache(&cache_root, MAX_VIRTUAL_FILE_AGE))
    {
        // Cannot spawn (thread limit reached): skip the sweep entirely rather
        // than blocking the request that triggered it.
        tracing::debug!(%error, "virtual file cache GC: could not spawn sweep thread");
    }
}

/// Delete stale virtual source files (and leftover temp files) under the
/// per-package cache directories, removing package directories that end up
/// empty. All failures are ignored — GC is strictly best-effort and every
/// entry can be regenerated on demand.
fn gc_cache(cache_root: &Path, max_age: std::time::Duration) {
    let now = std::time::SystemTime::now();
    let Ok(package_dirs) = fs::read_dir(cache_root) else {
        return;
    };
    for package_dir in package_dirs.flatten() {
        if package_dir.file_name() == ".zed" {
            continue;
        }
        let dir = package_dir.path();
        if !dir.is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut remaining = 0usize;
        let mut deleted_any = false;
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let is_virtual_source = name.ends_with(".al");
            let is_leftover_tmp = name.ends_with(".tmp");
            if !is_virtual_source && !is_leftover_tmp {
                remaining += 1;
                continue;
            }
            let age = fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| now.duration_since(modified).ok())
                .unwrap_or(std::time::Duration::ZERO);
            let expired = if is_leftover_tmp {
                // Temp files are renamed away within one call; anything older
                // than an hour was abandoned by a crashed writer.
                age > std::time::Duration::from_secs(60 * 60)
            } else {
                age > max_age
            };
            if expired && remove_readonly_file_if_exists(&path).is_ok() {
                deleted_any = true;
                continue;
            }
            remaining += 1;
        }
        // Remove only a directory this pass just emptied. A dir another request
        // freshly created (via `create_dir_all`) but not yet populated has zero
        // entries and zero deletions, so it is left alone — removing it would
        // break that concurrent writer.
        if deleted_any && remaining == 0 {
            let _ = fs::remove_dir(&dir);
        }
    }
}

/// Drop the read-only attribute on a cached virtual file so `remove_file`
/// can delete it.
fn clear_readonly(path: &Path) -> std::io::Result<()> {
    let mut perms = fs::metadata(path)?.permissions();
    // On unix `set_readonly(false)` sets mode 0o666 rather than restoring
    // the original mode, which is what clippy warns about and what this
    // call wants: the file is a cached virtual file about to be deleted, so
    // any writable mode does, and no umask bits need preserving.
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    fs::set_permissions(path, perms)
}

fn remove_readonly_file_if_exists(path: &Path) -> std::io::Result<()> {
    match clear_readonly(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[derive(Debug, Clone)]
pub enum MemberKind {
    Field,
    Key,
    Control(String),
    EnumValue,
    Procedure,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct MemberRange {
    pub line: u32,
    pub col_start: u32,
    pub col_end: u32,
}

pub fn find_member_range(path: &Path, member_name: &str, kind: MemberKind) -> Option<MemberRange> {
    let content = fs::read_to_string(path).ok()?;
    find_member_range_in_text(&content, member_name, kind)
}

/// Range of the object's own declaration name in the virtual file. Works for
/// both forms `get_or_create` produces: the synthetic outline (declaration on
/// line 0) and real embedded source (declaration after `namespace`/`using`
/// lines). Without this, navigating to an object passed `member_name=None` and
/// landed at `(0,0)` — the file start / outline — instead of the object.
pub fn find_object_range(path: &Path, entry: &SymbolEntry) -> Option<MemberRange> {
    let content = fs::read_to_string(path).ok()?;
    // Declaration line shape (both outline and alc source): `{kw} {id} {name}`
    // for ID-bearing kinds, `{kw} {name}` for name-scoped kinds (interface,
    // profile, controladdin, …) — real embedded source never carries a bogus
    // `0` for those, so both forms must match.
    let keyword = entry.kind.al_keyword().to_ascii_lowercase();
    let with_id = format!("{keyword} {} ", entry.id);
    let without_id = format!("{keyword} ");
    for (line_idx, line) in content.lines().enumerate() {
        let lead = line.len() - line.trim_start().len();
        let lowered = line[lead..].to_ascii_lowercase();
        let prefix = if lowered.starts_with(&with_id) {
            &with_id
        } else if !entry.kind.requires_numeric_id() && lowered.starts_with(&without_id) {
            &without_id
        } else {
            continue;
        };
        let name_start = lead + prefix.len();
        let rest = &line[name_start..];
        // Name runs to an ` extends ` clause, the opening ` {`, or end of line;
        // quotes (for multi-word names) are kept so the whole name highlights.
        let name_len = rest
            .to_ascii_lowercase()
            .find(" extends ")
            .or_else(|| rest.find(" {"))
            .unwrap_or(rest.len());
        let name = rest[..name_len].trim_end();
        if name.is_empty() {
            continue;
        }
        return Some(MemberRange {
            line: line_idx as u32,
            col_start: al_syntax::byte_col_to_utf16_col(line, name_start),
            col_end: al_syntax::byte_col_to_utf16_col(line, name_start + name.len()),
        });
    }
    None
}

/// Examines ZIP entry metadata directly from the file; no package payload or
/// source content is buffered.
pub fn app_has_source(app_path: &Path) -> std::io::Result<bool> {
    let mut file = fs::File::open(app_path)?;
    if file.metadata()?.len() > super::app_reader::MAX_APP_FILE_SIZE {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                ".app exceeds the {} byte inspection limit",
                super::app_reader::MAX_APP_FILE_SIZE
            ),
        ));
    }
    let mut magic = [0u8; 4];
    std::io::Read::read_exact(&mut file, &mut magic)?;
    if &magic != b"NAVX" {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "missing NAVX header in .app",
        ));
    }
    std::io::Seek::rewind(&mut file)?;
    crate::app_reader::check_archive_directory(&mut file)?;
    let mut archive = zip::ZipArchive::new(file)?;
    if archive.len() > super::app_reader::MAX_ARCHIVE_ENTRIES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                ".app contains {} entries; inspection limit is {}",
                archive.len(),
                super::app_reader::MAX_ARCHIVE_ENTRIES
            ),
        ));
    }

    for i in 0..archive.len() {
        let entry = archive.by_index_raw(i)?;
        if entry.name()?.to_ascii_lowercase().ends_with(".al") {
            return Ok(true);
        }
    }

    Ok(false)
}

fn extract_source_from_app(
    app_path: &Path,
    entry: &SymbolEntry,
) -> std::io::Result<Option<String>> {
    let index = source_index::get_or_build(app_path)?;
    index.extract_source_for_entry(entry)
}

fn sanitize_filename(s: &str) -> String {
    let mapped: Vec<char> = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    // A dot that starts the name or follows another dot becomes `_`, so the
    // result has no leading dot and no `..`.
    (0..mapped.len())
        .map(|i| {
            if mapped[i] == '.' && (i == 0 || mapped[i - 1] == '.') {
                '_'
            } else {
                mapped[i]
            }
        })
        .collect()
}

/// Stable cache filename for one exact source representation input.
///
/// Including the canonical package path, size, timestamp, and serialized
/// symbol metadata prevents a same-named package upgrade from serving an old
/// embedded file or outline. The human-readable prefix is bounded so long AL
/// identifiers cannot exceed common 255-byte filesystem component limits.
fn cache_filename(entry: &SymbolEntry, app_path: Option<&Path>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(VIRTUAL_FILE_CACHE_VERSION);
    if let Ok(metadata) = serde_json::to_vec(entry) {
        hasher.update(metadata);
    }
    match app_path {
        Some(path) => {
            hasher.update(b"package:");
            let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            hasher.update(canonical.to_string_lossy().as_bytes());
            match fs::metadata(path) {
                Ok(metadata) => {
                    hasher.update(metadata.len().to_le_bytes());
                    if let Ok(modified) = metadata.modified() {
                        match modified.duration_since(std::time::UNIX_EPOCH) {
                            Ok(duration) => {
                                hasher.update(duration.as_secs().to_le_bytes());
                                hasher.update(duration.subsec_nanos().to_le_bytes());
                            }
                            Err(error) => {
                                hasher.update(b"pre-epoch:");
                                hasher.update(error.duration().as_secs().to_le_bytes());
                                hasher.update(error.duration().subsec_nanos().to_le_bytes());
                            }
                        }
                    }
                }
                Err(error) => {
                    hasher.update(b"unavailable:");
                    hasher.update(error.kind().to_string().as_bytes());
                }
            }
        }
        None => hasher.update(b"metadata-only"),
    }
    let digest = format!("{:x}", hasher.finalize());

    let readable = sanitize_filename(&format!("{} {} {}", entry.kind, entry.id, entry.name));
    let mut bounded = String::new();
    for character in readable.chars() {
        if bounded.len() + character.len_utf8() > 180 {
            break;
        }
        bounded.push(character);
    }
    format!("{bounded}-{}.al", &digest[..24])
}

/// Notice prefixed to outlines reconstructed from package metadata.
///
/// The wording avoids AL member keywords because [`find_member_range`] scans
/// the rendered file as text.
pub const OUTLINE_NOTE: &str = "\
// Reconstructed public API from SymbolReference.json.\n\
// Implementation bodies are not included in AL symbol packages.\n\n";

/// Notice for an object whose package exposes identity metadata but no source
/// or member declarations from which to reconstruct a useful API outline.
pub const METADATA_ONLY_NOTE: &str = "\
// Package metadata only: original AL source and API member metadata are unavailable.\n\
// The declaration below exists solely to provide a stable navigation target.\n\n";

/// Render a package outline with [`OUTLINE_NOTE`].
pub fn render_outline_with_note(entry: &SymbolEntry) -> String {
    let body = render_outline(entry);
    let mut out = String::with_capacity(OUTLINE_NOTE.len() + body.len());
    out.push_str(OUTLINE_NOTE);
    out.push_str(&body);
    out
}

/// Whether `text` is a file this module rendered from symbols, not real
/// package source. Both renderers start with their note, so a prefix check is
/// reliable. Line numbers in such a file are not source lines.
pub fn is_generated_outline(text: &str) -> bool {
    text.starts_with(OUTLINE_NOTE) || text.starts_with(METADATA_ONLY_NOTE)
}

/// The directory name under [`cache_dir`] that holds the files of `package`.
pub fn package_dir_name(package: &str) -> String {
    sanitize_filename(package)
}

pub fn render_metadata_only_with_note(entry: &SymbolEntry) -> String {
    let body = render_outline(entry);
    let mut out = String::with_capacity(METADATA_ONLY_NOTE.len() + body.len());
    out.push_str(METADATA_ONLY_NOTE);
    out.push_str(&body);
    out
}

/// Produces valid AL syntax with full procedure signatures (parameters + types + return type),
/// field declarations (id + name + type), key declarations, enum values, event declarations
/// with attributes, and global variables. This is the standard output for packages without
/// embedded source — not a degraded mode.
pub fn render_outline(entry: &SymbolEntry) -> String {
    use super::model::{FieldSymbol, MethodSymbol, ObjectKind};

    fn format_name(name: &str) -> String {
        // Quote unless the name is a plain AL identifier (letter/underscore
        // start, alphanumeric/underscore continuation). A closed allowlist of
        // "special" characters under-quoted names containing `%`, `+`, `,`,
        // leading digits, etc., producing invalid AL outlines. Doubled quotes
        // escape embedded `"` characters.
        let mut chars = name.chars();
        let is_plain_identifier = match chars.next() {
            Some(first) => {
                (first.is_ascii_alphabetic() || first == '_')
                    && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
            }
            None => false,
        };
        if is_plain_identifier {
            name.to_string()
        } else {
            format!("\"{}\"", name.replace('"', "\"\""))
        }
    }

    fn render_field(out: &mut String, f: &FieldSymbol) {
        let n = format_name(&f.name);
        if f.type_name.is_empty() {
            out.push_str(&format!("        field({}; {}) {{ }}\n", f.id, n));
        } else {
            out.push_str(&format!(
                "        field({}; {}; {}) {{ }}\n",
                f.id, n, f.type_name
            ));
        }
    }

    fn render_method(out: &mut String, m: &MethodSymbol, has_body: bool) {
        for attr in &m.attributes {
            out.push_str(&format!("    [{}", attr.name));
            if !attr.arguments.is_empty() {
                out.push_str(&format!("({})", attr.arguments.join(", ")));
            }
            out.push_str("]\n");
        }

        let params: Vec<String> = m
            .parameters
            .iter()
            .map(|p| {
                let var_prefix = if p.is_var { "var " } else { "" };
                format!("{}{}: {}", var_prefix, format_name(&p.name), p.type_name)
            })
            .collect();

        let access = if m.is_local {
            "local "
        } else if m.is_protected {
            "protected "
        } else if m.is_internal {
            "internal "
        } else {
            ""
        };
        out.push_str(&format!(
            "    {}procedure {}({})",
            access,
            format_name(&m.name),
            params.join("; ")
        ));
        if let Some(ref ret) = m.return_type {
            out.push_str(&format!(": {}", ret));
        }
        out.push_str(";\n");
        if has_body {
            out.push_str("    begin\n    end;\n");
        }
    }

    let mut out = String::new();
    let name_str = format_name(&entry.name);
    let kw = entry.kind.al_keyword();

    // Name-scoped kinds (interface, profile, controladdin, …) declare no
    // numeric object ID in AL; rendering the internal `0` sentinel would
    // produce invalid AL like `interface 0 "My Contract"`.
    let id_part = if entry.kind.requires_numeric_id() {
        format!("{} ", entry.id)
    } else {
        String::new()
    };
    if let Some(ref extends) = entry.extends {
        let ext = format_name(extends);
        out.push_str(&format!("{kw} {id_part}{name_str} extends {ext}\n"));
    } else {
        out.push_str(&format!("{kw} {id_part}{name_str}\n"));
    }
    out.push_str("{\n");

    if !entry.fields.is_empty() {
        out.push_str("    fields\n    {\n");
        for f in &entry.fields {
            render_field(&mut out, f);
        }
        out.push_str("    }\n\n");
    }

    if !entry.keys.is_empty() {
        out.push_str("    keys\n    {\n");
        for k in &entry.keys {
            let fields = k
                .field_names
                .iter()
                .map(|field| format_name(field))
                .collect::<Vec<_>>()
                .join(", ");
            out.push_str(&format!(
                "        key({}; {}) {{ }}\n",
                format_name(&k.name),
                fields
            ));
        }
        out.push_str("    }\n\n");
    }

    if !entry.enum_values.is_empty() {
        for v in &entry.enum_values {
            let v_name = format_name(&v.name);
            out.push_str(&format!("    value({}; {}) {{ }}\n", v.ordinal, v_name));
        }
        out.push('\n');
    }

    if !entry.variables.is_empty() {
        out.push_str("    var\n");
        for v in &entry.variables {
            let prot = if v.is_protected { "protected " } else { "" };
            out.push_str(&format!(
                "        {}{}: {};\n",
                prot,
                format_name(&v.name),
                v.type_name
            ));
        }
        out.push('\n');
    }

    // Interface and controladdin procedures are declarations with no body in AL.
    let has_body = !matches!(entry.kind, ObjectKind::Interface | ObjectKind::ControlAddIn);
    for m in &entry.methods {
        render_method(&mut out, m, has_body);
    }

    out.push_str("}\n");
    out
}

/// Creates `dir` with mode 0o700 on Unix. The `set_permissions` call also
/// tightens a directory that already exists.
fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        builder.mode(0o700);
        builder.create(dir)?;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)?;
    }
    Ok(())
}

fn enforce_readonly(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_mode(0o400);
        fs::set_permissions(path, perms)?;
    }
    #[cfg(not(unix))]
    {
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_readonly(true);
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

fn ensure_readonly_settings(cache_root: &Path) -> std::io::Result<()> {
    let settings_dir = cache_root.join(".zed");
    let settings_path = settings_dir.join("settings.json");
    fs::create_dir_all(&settings_dir)?;

    let mut settings = match fs::read_to_string(&settings_path) {
        Ok(text) => serde_json::from_str::<serde_json::Value>(&text).map_err(|error| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "invalid virtual-source settings at '{}': {error}",
                    settings_path.display()
                ),
            )
        })?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => serde_json::json!({}),
        Err(error) => return Err(error),
    };

    let object = settings.as_object_mut().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "virtual-source settings at '{}' must contain a JSON object",
                settings_path.display()
            ),
        )
    })?;

    let pattern = "symbols/**/*.al";
    match object.get_mut("read_only_files") {
        Some(value) => {
            let patterns = value.as_array_mut().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "'read_only_files' in '{}' must be an array of strings",
                        settings_path.display()
                    ),
                )
            })?;
            if patterns.iter().any(|value| !value.is_string()) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "'read_only_files' in '{}' must contain only strings",
                        settings_path.display()
                    ),
                ));
            }
            if patterns.iter().any(|value| value.as_str() == Some(pattern)) {
                return Ok(());
            }
            patterns.push(serde_json::Value::String(pattern.to_owned()));
        }
        None => {
            object.insert(
                "read_only_files".to_owned(),
                serde_json::Value::Array(vec![serde_json::Value::String(pattern.to_owned())]),
            );
        }
    }

    let mut serialized = serde_json::to_vec_pretty(&settings).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "failed to serialize virtual-source settings for '{}': {error}",
                settings_path.display()
            ),
        )
    })?;
    serialized.push(b'\n');
    atomic_write_settings(&settings_path, &serialized)
}

fn atomic_write_settings(path: &Path, content: &[u8]) -> std::io::Result<()> {
    static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("settings.json");
    let temp_path = path.with_file_name(format!(
        ".{filename}.{}.{}.tmp",
        std::process::id(),
        sequence
    ));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)?;
        file.write_all(content)?;
        file.flush()?;
        file.sync_all()
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }

    if let Err(error) = atomic_replace(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    sync_parent_directory(path)?;
    Ok(())
}

#[cfg(not(windows))]
fn atomic_replace(source: &Path, target: &Path) -> std::io::Result<()> {
    fs::rename(source, target)
}

#[cfg(windows)]
fn atomic_replace(source: &Path, target: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    let source: Vec<u16> = source
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let target: Vec<u16> = target
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY: both buffers are live, NUL-terminated UTF-16 paths for the
    // duration of the call. MoveFileExW does not retain either pointer.
    let result = unsafe {
        MoveFileExW(
            source.as_ptr(),
            target.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };
    if result == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(unix)]
fn sync_parent_directory(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("'{}' has no parent directory", path.display()),
        )
    })?;
    fs::File::open(parent)?.sync_all()
}

#[cfg(not(unix))]
fn sync_parent_directory(_path: &Path) -> std::io::Result<()> {
    // MoveFileExW uses MOVEFILE_WRITE_THROUGH on Windows. Other targets have
    // no portable directory-fsync primitive in std.
    Ok(())
}

fn find_member_range_in_text(
    content: &str,
    member_name: &str,
    kind: MemberKind,
) -> Option<MemberRange> {
    let needle = member_name.identifier_key();

    for (line_idx, line) in content.lines().enumerate() {
        let range = match kind {
            MemberKind::Procedure => find_procedure_range(line, &needle),
            MemberKind::Field => find_call_range(line, "field", 1, &needle),
            MemberKind::Key => find_call_range(line, "key", 0, &needle),
            MemberKind::EnumValue => find_call_range(line, "value", 1, &needle),
            MemberKind::Control(ref k) => find_call_range(line, k, 0, &needle),
            MemberKind::Unknown => find_procedure_range(line, &needle)
                .or_else(|| find_call_range(line, "field", 1, &needle))
                .or_else(|| find_call_range(line, "value", 1, &needle)),
        };

        if let Some((col_start, col_end)) = range {
            // The inner parsers (`find_procedure_range` / `find_call_range`)
            // operate on the line's bytes, so `col_start`/`col_end` are byte
            // offsets. LSP `Position.character` is a UTF-16 code-unit offset,
            // so convert before reporting — otherwise deep-linking into a
            // virtual `.app` member whose line contains non-ASCII characters
            // (e.g. an accented field name) lands at the wrong column.
            return Some(MemberRange {
                line: line_idx as u32,
                col_start: al_syntax::byte_col_to_utf16_col(line, col_start),
                col_end: al_syntax::byte_col_to_utf16_col(line, col_end),
            });
        }
    }
    None
}

fn find_procedure_range(line: &str, needle: &str) -> Option<(usize, usize)> {
    if line.trim_start().starts_with("//") {
        return None;
    }
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &line[start..i];
            if word.eq_ignore_ascii_case("procedure") || word.eq_ignore_ascii_case("trigger") {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if let Some((name, col_start, col_end)) = parse_name_token(line, bytes, j) {
                    if name.identifier_key() == needle {
                        return Some((col_start, col_end));
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn find_call_range(
    line: &str,
    keyword: &str,
    arg_index: usize,
    needle: &str,
) -> Option<(usize, usize)> {
    if line.trim_start().starts_with("//") {
        return None;
    }
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if is_ident_start(bytes[i]) {
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &line[start..i];
            if word.eq_ignore_ascii_case(keyword) {
                let mut j = i;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && bytes[j] == b'(' {
                    if let Some((name, col_start, col_end)) =
                        parse_call_arg(line, bytes, j + 1, arg_index)
                    {
                        if name.identifier_key() == needle {
                            return Some((col_start, col_end));
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    None
}

fn parse_call_arg(
    line: &str,
    bytes: &[u8],
    mut i: usize,
    target_index: usize,
) -> Option<(String, usize, usize)> {
    let mut arg_idx = 0usize;
    loop {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] == b')' {
            return None;
        }
        let (name, col_start, col_end) = parse_name_token(line, bytes, i)?;
        let mut token_end = col_end;
        if col_start > 0 && bytes[col_start.saturating_sub(1)] == b'"' {
            token_end = col_end.saturating_add(1);
        }
        if arg_idx == target_index {
            return Some((name, col_start, col_end));
        }
        i = token_end;
        let mut depth = 0i32;
        let mut in_string = false;
        while i < bytes.len() {
            let b = bytes[i];
            if in_string {
                if b == b'"' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'"' {
                        i += 2;
                        continue;
                    }
                    in_string = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'"' => {
                    in_string = true;
                    i += 1;
                }
                b'(' => {
                    depth += 1;
                    i += 1;
                }
                b')' => {
                    if depth == 0 {
                        return None;
                    }
                    depth -= 1;
                    i += 1;
                }
                b';' | b',' => {
                    if depth == 0 {
                        i += 1;
                        break;
                    }
                    i += 1;
                }
                _ => i += 1,
            }
        }
        arg_idx += 1;
    }
}

fn parse_name_token(line: &str, bytes: &[u8], mut i: usize) -> Option<(String, usize, usize)> {
    if i >= bytes.len() {
        return None;
    }
    if bytes[i] == b'"' {
        let start_col = i + 1;
        let (name, end) = parse_quoted_ident(bytes, i)?;
        // end points to the byte after the closing `"`, so col_end = end - 1
        return Some((name, start_col, end - 1));
    }

    let start_col = i;
    while i < bytes.len()
        && !bytes[i].is_ascii_whitespace()
        && bytes[i] != b';'
        && bytes[i] != b','
        && bytes[i] != b')'
        && bytes[i] != b'('
    {
        i += 1;
    }
    if i == start_col {
        None
    } else {
        let name = line[start_col..i].trim().to_string();
        Some((name, start_col, i))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn app_has_source_counts_central_headers_before_the_parse() {
        let mut package = tempfile::NamedTempFile::new().unwrap();
        std::io::Write::write_all(
            &mut package,
            &crate::app_reader::zip64_app_with_uncounted_headers(),
        )
        .unwrap();
        let error = app_has_source(package.path()).unwrap_err().to_string();
        assert!(error.contains("too many entries"), "{error}");
    }

    fn write_app_with_raw_source(source: &[u8]) -> tempfile::NamedTempFile {
        let mut zip_bytes = Vec::new();
        {
            let cursor = Cursor::new(&mut zip_bytes);
            let mut zip = zip::ZipWriter::new(cursor);
            zip.start_file(
                "src/SalesPost.Codeunit.al",
                zip::write::SimpleFileOptions::default(),
            )
            .unwrap();
            zip.write_all(source).unwrap();
            zip.finish().unwrap();
        }

        let mut app = tempfile::NamedTempFile::new().unwrap();
        app.write_all(b"NAVX").unwrap();
        app.write_all(&1u32.to_le_bytes()).unwrap();
        app.write_all(&40u32.to_le_bytes()).unwrap();
        app.write_all(&[0u8; 28]).unwrap();
        app.write_all(&zip_bytes).unwrap();
        app.flush().unwrap();
        app
    }

    #[test]
    fn find_member_range_ascii_field_columns() {
        // ASCII line: byte offsets and UTF-16 columns coincide.
        let text = "        field(1; \"Test\"; Code) { }";
        let r = find_member_range_in_text(text, "Test", MemberKind::Field).unwrap();
        assert_eq!(r.line, 0);
        // The opening quote is at byte 17, name "Test" starts at col 18.
        let expected_start = text.find("Test").unwrap() as u32;
        assert_eq!(r.col_start, expected_start);
        assert_eq!(r.col_end, expected_start + 4);
    }

    #[test]
    fn find_member_range_reports_utf16_columns_for_non_ascii_name() {
        // The field name contains a 2-byte-UTF-8 / 1-UTF-16-unit character
        // ("ë"). col_end must be the UTF-16 offset, not the byte offset, so
        // an editor deep-link lands on the right column.
        let text = "        field(1; \"Tëst\"; Code) { }";
        let r = find_member_range_in_text(text, "Tëst", MemberKind::Field).unwrap();
        assert_eq!(r.line, 0);

        // Everything before the name is ASCII, so col_start is unaffected.
        let name_byte_start = text.find("Tëst").unwrap();
        let prefix = &text[..name_byte_start];
        let expected_start = al_syntax::byte_col_to_utf16_col(text, name_byte_start);
        assert_eq!(r.col_start, expected_start);
        assert_eq!(r.col_start, prefix.chars().count() as u32);

        // "Tëst" is 4 chars / 4 UTF-16 units but 5 UTF-8 bytes, so a byte-
        // based col_end would be one too large.
        assert_eq!(r.col_end, r.col_start + 4);
        let byte_end = name_byte_start + "Tëst".len();
        assert!(
            (byte_end as u32) > r.col_end,
            "byte offset ({byte_end}) must exceed the UTF-16 col_end ({}) for a non-ASCII name",
            r.col_end
        );
    }

    #[test]
    fn find_member_range_procedure_after_non_ascii_is_utf16() {
        // Non-ASCII *before* the matched name shifts both columns; verify
        // col_start is the UTF-16 offset rather than the byte offset.
        let text = "    // café\n    procedure Foo()";
        let r = find_member_range_in_text(text, "Foo", MemberKind::Procedure).unwrap();
        // The procedure is on line index 1; the prefix on that line is ASCII.
        assert_eq!(r.line, 1);
        let line1 = text.lines().nth(1).unwrap();
        let expected_start = al_syntax::byte_col_to_utf16_col(line1, line1.find("Foo").unwrap());
        assert_eq!(r.col_start, expected_start);
        assert_eq!(r.col_end, r.col_start + 3);
    }

    use crate::model::{MethodSymbol, ObjectKind, ParameterSymbol};

    fn package_codeunit() -> SymbolEntry {
        SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 80,
            name: "Sales-Post".to_string(),
            package: "Base Application".to_string(),
            methods: vec![MethodSymbol {
                name: "PostDocument".to_string(),
                parameters: vec![ParameterSymbol {
                    name: "Preview".to_string(),
                    type_name: "Boolean".to_string(),
                    is_var: false,
                }],
                return_type: Some("Boolean".to_string()),
                attributes: Vec::new(),
                is_local: false,
                is_internal: false,
                is_protected: false,
            }],
            ..Default::default()
        }
    }

    #[test]
    fn render_outline_carries_no_implementation_body() {
        // Each procedure renders with an empty `begin end;` body. The `.app`
        // package does not ship the implementation, so the body stays empty.
        let outline = render_outline(&package_codeunit());
        assert!(
            outline.contains(
                "procedure PostDocument(Preview: Boolean): Boolean;\n    begin\n    end;\n"
            ),
            "outline should render the signature with an empty body; got:\n{outline}"
        );
    }

    /// Name-scoped kinds (interface, profile, …) must render without the
    /// internal `0` id sentinel: `interface 0 "X"` is not valid AL.
    #[test]
    fn render_outline_omits_id_for_name_scoped_kinds() {
        let interface = SymbolEntry {
            kind: ObjectKind::Interface,
            id: 0,
            name: "My Contract".to_string(),
            methods: vec![MethodSymbol {
                name: "Run".to_string(),
                parameters: Vec::new(),
                return_type: None,
                attributes: Vec::new(),
                is_local: false,
                is_internal: false,
                is_protected: false,
            }],
            ..Default::default()
        };
        let outline = render_outline(&interface);
        assert!(
            outline.starts_with("interface \"My Contract\"\n"),
            "got:\n{outline}"
        );
        assert!(!outline.contains("interface 0"), "got:\n{outline}");

        let profile = SymbolEntry {
            kind: ObjectKind::Profile,
            id: 0,
            name: "Operator".to_string(),
            ..Default::default()
        };
        let outline = render_outline(&profile);
        assert!(outline.starts_with("profile Operator\n"), "got:\n{outline}");

        // ID-bearing kinds keep their id.
        let outline = render_outline(&package_codeunit());
        assert!(outline.starts_with("codeunit 80 \"Sales-Post\"\n"));
    }

    /// Any name that is not a plain identifier must be quoted — the previous
    /// closed character allowlist left `%`, `+`, `,`, leading digits, etc.
    /// unquoted and produced invalid AL.
    #[test]
    fn render_outline_quotes_all_non_identifier_names() {
        for name in ["100% Done", "A+B", "Q,R", "1stObject", "Käufer:Liste"] {
            let entry = SymbolEntry {
                kind: ObjectKind::Codeunit,
                id: 50_100,
                name: name.to_string(),
                ..Default::default()
            };
            let outline = render_outline(&entry);
            assert!(
                outline.starts_with(&format!("codeunit 50100 \"{name}\"\n")),
                "name {name:?} must be quoted; got:\n{outline}"
            );
        }
        // Plain identifiers stay unquoted; embedded quotes are doubled.
        let entry = SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 1,
            name: "PlainName_1".to_string(),
            ..Default::default()
        };
        assert!(render_outline(&entry).starts_with("codeunit 1 PlainName_1\n"));
        let entry = SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 1,
            name: "Has\"Quote".to_string(),
            ..Default::default()
        };
        assert!(render_outline(&entry).starts_with("codeunit 1 \"Has\"\"Quote\"\n"));
    }

    /// BC's own tables use names like `No.` and `Entry No.` for fields, keys,
    /// parameters and variables. The outline claims to be valid AL, so the
    /// generated text has to parse.
    #[test]
    fn render_outline_of_bc_style_names_parses_as_al() {
        use crate::model::{FieldSymbol, KeySymbol, MethodSymbol, ParameterSymbol, VariableSymbol};

        let entry = SymbolEntry {
            kind: ObjectKind::Table,
            id: 18,
            name: "Customer".to_string(),
            fields: vec![
                FieldSymbol {
                    id: 1,
                    name: "No.".to_string(),
                    type_name: "Code[20]".to_string(),
                    properties: Vec::new(),
                },
                FieldSymbol {
                    id: 2,
                    name: "Entry No.".to_string(),
                    type_name: "Integer".to_string(),
                    properties: Vec::new(),
                },
            ],
            keys: vec![KeySymbol {
                name: "Key1".to_string(),
                field_names: vec!["No.".to_string(), "Entry No.".to_string()],
                properties: Vec::new(),
            }],
            variables: vec![VariableSymbol {
                name: "Sales Header".to_string(),
                type_name: "Record \"Sales Header\"".to_string(),
                is_protected: false,
            }],
            methods: vec![MethodSymbol {
                name: "Post Document".to_string(),
                parameters: vec![ParameterSymbol {
                    name: "Line No.".to_string(),
                    type_name: "Integer".to_string(),
                    is_var: true,
                }],
                return_type: Some("Boolean".to_string()),
                attributes: Vec::new(),
                is_local: false,
                is_internal: false,
                is_protected: false,
            }],
            ..Default::default()
        };

        let outline = render_outline(&entry);
        for expected in [
            "key(Key1; \"No.\", \"Entry No.\")",
            "procedure \"Post Document\"(var \"Line No.\": Integer)",
            "\"Sales Header\": Record \"Sales Header\";",
        ] {
            assert!(outline.contains(expected), "missing {expected}:\n{outline}");
        }

        let parsed = al_syntax::AlParser::parse_quick(&outline);
        assert!(
            parsed.errors.is_empty(),
            "generated outline does not parse: {:?}\n{outline}",
            parsed
                .errors
                .iter()
                .map(|error| error.message.clone())
                .collect::<Vec<_>>()
        );
    }

    /// Object-level navigation must work for ID-less kinds in both rendered
    /// outlines and real embedded source (`interface "X" {` has no `0`).
    #[test]
    fn find_object_range_matches_idless_declarations() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("iface.al");
        fs::write(
            &path,
            "// header comment\ninterface \"Source Contract\"\n{\n    procedure Run();\n}\n",
        )
        .unwrap();
        let entry = SymbolEntry {
            kind: ObjectKind::Interface,
            id: 0,
            name: "Source Contract".to_string(),
            ..Default::default()
        };
        let range = find_object_range(&path, &entry).expect("ID-less declaration must be found");
        assert_eq!(range.line, 1);
    }

    #[test]
    fn gc_cache_removes_stale_entries_and_empty_package_dirs() {
        let root = tempfile::tempdir().unwrap();
        let pkg_dir = root.path().join("Old_Package");
        fs::create_dir_all(&pkg_dir).unwrap();
        let stale = pkg_dir.join("Codeunit_80_Old-abc.al");
        let fresh = pkg_dir.join("Codeunit_81_New-def.al");
        fs::write(&stale, "codeunit 80 Old { }").unwrap();
        fs::write(&fresh, "codeunit 81 New { }").unwrap();
        let old_time =
            std::time::SystemTime::now() - std::time::Duration::from_secs(90 * 24 * 60 * 60);
        let file = fs::OpenOptions::new().write(true).open(&stale).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        drop(file);

        gc_cache(root.path(), MAX_VIRTUAL_FILE_AGE);
        assert!(!stale.exists(), "stale entry must be deleted");
        assert!(fresh.exists(), "fresh entry must survive");
        assert!(pkg_dir.exists(), "non-empty package dir must survive");

        // Age the remaining entry too: the directory should be swept away.
        let file = fs::OpenOptions::new().write(true).open(&fresh).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(old_time))
            .unwrap();
        drop(file);
        gc_cache(root.path(), MAX_VIRTUAL_FILE_AGE);
        assert!(!pkg_dir.exists(), "emptied package dir must be removed");
    }

    #[test]
    fn render_outline_with_note_documents_the_limitation() {
        let entry = package_codeunit();
        let noted = render_outline_with_note(&entry);

        assert!(noted.starts_with(OUTLINE_NOTE));
        assert!(noted.contains("Reconstructed public API"));
        assert!(noted.contains("Implementation bodies are not included"));
        assert!(noted.contains("codeunit 80 \"Sales-Post\""));
        assert!(noted.contains("procedure PostDocument(Preview: Boolean): Boolean;"));

        assert!(!render_outline(&entry).starts_with(OUTLINE_NOTE));
    }

    #[test]
    fn outline_note_does_not_shadow_member_navigation() {
        let noted = render_outline_with_note(&package_codeunit());
        let r = find_member_range_in_text(&noted, "PostDocument", MemberKind::Procedure)
            .expect("member must still be locatable past the prepended note");
        let line = noted.lines().nth(r.line as usize).unwrap();
        assert!(line.contains("procedure PostDocument"));
    }

    #[test]
    fn readonly_settings_preserve_existing_fields_and_add_pattern() {
        let cache = tempfile::tempdir().unwrap();
        let settings_dir = cache.path().join(".zed");
        fs::create_dir_all(&settings_dir).unwrap();
        fs::write(
            settings_dir.join("settings.json"),
            r#"{"theme":"One Dark","read_only_files":["generated/**"]}"#,
        )
        .unwrap();

        ensure_readonly_settings(cache.path()).expect("valid settings should be extended");

        let settings: serde_json::Value =
            serde_json::from_slice(&fs::read(settings_dir.join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings["theme"], "One Dark");
        assert_eq!(
            settings["read_only_files"],
            serde_json::json!(["generated/**", "symbols/**/*.al"])
        );
    }

    #[test]
    fn atomic_settings_write_replaces_an_existing_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("settings.json");
        fs::write(&path, b"old").unwrap();

        atomic_write_settings(&path, b"new\n").unwrap();

        assert_eq!(fs::read(&path).unwrap(), b"new\n");
        assert_eq!(
            fs::read_dir(directory.path())
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| { entry.file_name().to_string_lossy().ends_with(".tmp") })
                .count(),
            0,
            "successful replacement must not leak a temporary file"
        );
    }

    #[test]
    fn readonly_settings_reject_malformed_json_without_overwriting_it() {
        let cache = tempfile::tempdir().unwrap();
        let settings_dir = cache.path().join(".zed");
        fs::create_dir_all(&settings_dir).unwrap();
        let settings_path = settings_dir.join("settings.json");
        let original = b"{ definitely not valid json";
        fs::write(&settings_path, original).unwrap();

        let error = ensure_readonly_settings(cache.path()).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(settings_path).unwrap(), original);
    }

    #[test]
    fn readonly_settings_reject_invalid_pattern_shape_without_overwriting_it() {
        let cache = tempfile::tempdir().unwrap();
        let settings_dir = cache.path().join(".zed");
        fs::create_dir_all(&settings_dir).unwrap();
        let settings_path = settings_dir.join("settings.json");
        let original = br#"{"read_only_files":["generated/**",42]}"#;
        fs::write(&settings_path, original).unwrap();

        let error = ensure_readonly_settings(cache.path()).unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert_eq!(fs::read(settings_path).unwrap(), original);
    }

    #[test]
    fn is_generated_outline_tells_outlines_from_source() {
        let entry = package_codeunit();
        assert!(is_generated_outline(&render_outline_with_note(&entry)));
        assert!(is_generated_outline(&render_metadata_only_with_note(
            &entry
        )));
        assert!(!is_generated_outline("codeunit 50100 Foo\n{\n}\n"));
        assert_eq!(package_dir_name("Base Application"), "Base_Application");
    }

    #[test]
    #[serial_test::serial]
    fn get_or_create_writes_the_note_for_a_sourceless_package() {
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", tmp.path());

        let entry = package_codeunit();
        let path = get_or_create(&entry, None).expect("virtual file should be written");
        let content = fs::read_to_string(&path).expect("virtual file should be readable");

        match prev {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        assert!(
            content.contains("Implementation bodies are not included"),
            "virtual file must document the no-body limitation; got:\n{content}"
        );
        assert!(content.contains("codeunit 80 \"Sales-Post\""));
        assert!(content
            .contains("procedure PostDocument(Preview: Boolean): Boolean;\n    begin\n    end;\n"));
    }

    /// A hand-edited or half-written `.zed/settings.json` in the symbol cache
    /// used to fail every package navigation. The file only makes the editor
    /// mark generated files read only.
    #[test]
    #[serial_test::serial]
    fn a_malformed_editor_settings_file_does_not_block_navigation() {
        let cache = tempfile::tempdir().unwrap();
        let previous_cache = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", cache.path());

        let settings_dir = cache_dir().join(".zed");
        fs::create_dir_all(&settings_dir).unwrap();
        let settings_path = settings_dir.join("settings.json");
        fs::write(&settings_path, b"{ definitely not valid json").unwrap();

        let result = get_or_create(&package_codeunit(), None);

        match previous_cache {
            Some(value) => std::env::set_var("XDG_CACHE_HOME", value),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        let path = result.expect("navigation must not depend on the editor settings file");
        assert!(fs::read_to_string(path).unwrap().contains("codeunit 80"));
        assert_eq!(
            fs::read(&settings_path).unwrap(),
            b"{ definitely not valid json",
            "someone's settings file is not ours to rewrite"
        );
    }

    /// The background sweep deletes cached files older than 30 days. A request
    /// that reuses an existing file must not fail when the sweep removes it
    /// between the existence check and the read.
    #[test]
    #[serial_test::serial]
    fn a_swept_cache_entry_is_regenerated_rather_than_reported_missing() {
        let cache = tempfile::tempdir().unwrap();
        let previous_cache = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", cache.path());

        let entry = package_codeunit();
        let first = get_or_create(&entry, None).expect("first materialization");
        assert!(first.is_file());

        SWEEP_BEFORE_READ.store(true, std::sync::atomic::Ordering::SeqCst);
        let result = get_or_create(&entry, None);
        SWEEP_BEFORE_READ.store(false, std::sync::atomic::Ordering::SeqCst);

        match previous_cache {
            Some(value) => std::env::set_var("XDG_CACHE_HOME", value),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        let path = result.expect("a swept entry must be regenerated, not reported missing");
        assert!(fs::read_to_string(path).unwrap().contains("codeunit 80"));
    }

    #[test]
    #[serial_test::serial]
    fn materialization_rejects_non_utf8_embedded_source_without_caching_outline() {
        let cache = tempfile::tempdir().unwrap();
        let previous_cache = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", cache.path());

        let mut source = b"codeunit 80 \"Sales-Post\"\n{\n".to_vec();
        source.extend_from_slice(&[0xff, b'\n', b'}']);
        let app = write_app_with_raw_source(&source);
        let entry = package_codeunit();
        let expected_path = cache_dir()
            .join(sanitize_filename(&entry.package))
            .join(cache_filename(&entry, Some(app.path())));
        let error = get_or_create_with_availability(&entry, Some(app.path())).unwrap_err();

        match previous_cache {
            Some(value) => std::env::set_var("XDG_CACHE_HOME", value),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("not UTF-8"));
        assert!(
            !expected_path.exists(),
            "a failed extraction must not leave a cached outline"
        );
    }

    #[test]
    #[serial_test::serial]
    fn materialization_labels_identity_only_fallback() {
        let cache = tempfile::tempdir().unwrap();
        let previous_cache = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", cache.path());

        let entry = SymbolEntry {
            kind: crate::ObjectKind::Page,
            id: 50_100,
            name: "Identity Only".to_string(),
            package: "Metadata App".to_string(),
            ..Default::default()
        };
        let materialized =
            get_or_create_with_availability(&entry, None).expect("metadata fallback");
        let content = fs::read_to_string(&materialized.path).unwrap();

        match previous_cache {
            Some(value) => std::env::set_var("XDG_CACHE_HOME", value),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        assert_eq!(materialized.availability, SourceAvailability::MetadataOnly);
        assert!(content.starts_with(METADATA_ONLY_NOTE));
    }

    #[test]
    #[serial_test::serial]
    fn virtual_cache_key_changes_with_symbol_metadata() {
        let cache = tempfile::tempdir().unwrap();
        let previous_cache = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", cache.path());

        let first = package_codeunit();
        let mut second = first.clone();
        second.methods[0].name = "PostReplacement".to_string();

        let first_path = get_or_create(&first, None).expect("first outline");
        let second_path = get_or_create(&second, None).expect("replacement outline");
        let second_content = fs::read_to_string(&second_path).unwrap();

        match previous_cache {
            Some(value) => std::env::set_var("XDG_CACHE_HOME", value),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        assert_ne!(first_path, second_path);
        assert!(second_content.contains("procedure PostReplacement"));
        assert!(!second_content.contains("procedure PostDocument"));
    }

    #[test]
    #[serial_test::serial]
    fn virtual_cache_key_changes_with_package_path() {
        let cache = tempfile::tempdir().unwrap();
        let previous_cache = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", cache.path());

        let first_app = write_app_with_raw_source(
            b"codeunit 80 \"Sales-Post\" { procedure First() begin end; }",
        );
        let second_app = write_app_with_raw_source(
            b"codeunit 80 \"Sales-Post\" { procedure Second() begin end; }",
        );
        let entry = package_codeunit();

        let first =
            get_or_create_with_availability(&entry, Some(first_app.path())).expect("first source");
        let second = get_or_create_with_availability(&entry, Some(second_app.path()))
            .expect("replacement source");
        let second_content = fs::read_to_string(&second.path).unwrap();

        match previous_cache {
            Some(value) => std::env::set_var("XDG_CACHE_HOME", value),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        assert_ne!(first.path, second.path);
        assert!(second_content.contains("procedure Second"));
        assert!(!second_content.contains("procedure First"));
    }

    #[test]
    #[serial_test::serial]
    fn package_name_dotdot_stays_under_root() {
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", tmp.path());

        let mut entry = package_codeunit();
        entry.package = "..".to_string();
        let result = get_or_create(&entry, None);
        let root = fs::canonicalize(cache_dir());

        match prev {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        let path = result.expect("virtual file should be written");
        let root = root.expect("symbol cache root should exist");
        let written = fs::canonicalize(&path).expect("virtual file should resolve");
        assert!(
            written.starts_with(&root),
            "virtual file {} is outside the cache root {}",
            written.display(),
            root.display()
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn virtual_dirs_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("XDG_CACHE_HOME");
        std::env::set_var("XDG_CACHE_HOME", tmp.path());

        let result = get_or_create(&package_codeunit(), None);

        match prev {
            Some(v) => std::env::set_var("XDG_CACHE_HOME", v),
            None => std::env::remove_var("XDG_CACHE_HOME"),
        }

        let path = result.expect("virtual file should be written");
        let dir = path.parent().expect("virtual file has a parent directory");
        let mode = fs::metadata(dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "{} should be private", dir.display());
    }

    #[test]
    fn outline_parses_without_errors() {
        let mut entry = package_codeunit();
        entry.kind = ObjectKind::Table;
        entry.keys = vec![crate::model::KeySymbol {
            name: "PK".to_string(),
            field_names: vec!["No.".to_string()],
            properties: Vec::new(),
        }];
        let outline = render_outline(&entry);
        let parsed = al_syntax::AlParser::parse_quick(&outline);
        assert!(
            !parsed.tree.root_node().has_error(),
            "outline has ERROR nodes: {}\n{outline}",
            parsed.tree.root_node().to_sexp()
        );
        // The tree-sitter grammar also accepts a key without braces and a
        // procedure without a body, which alc rejects, so check the text too.
        assert!(outline.contains("key(PK; \"No.\") { }"), "{outline}");
        assert!(outline.contains("    begin\n    end;\n"), "{outline}");
    }

    #[test]
    fn uppercase_extends_highlights_name_only() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ext.al");
        fs::write(&path, "tableextension 50100 MyExt EXTENDS Customer {\n}\n").unwrap();
        let entry = SymbolEntry {
            kind: ObjectKind::TableExtension,
            id: 50100,
            name: "MyExt".to_string(),
            ..Default::default()
        };
        let range = find_object_range(&path, &entry).expect("declaration should be found");
        assert_eq!((range.line, range.col_start, range.col_end), (0, 21, 26));
    }

    #[test]
    fn procedure_range_skips_comment() {
        assert_eq!(
            find_procedure_range(
                "    // procedure PostDocument(Preview: Boolean);",
                "postdocument"
            ),
            None
        );
        assert!(find_procedure_range(
            "    procedure PostDocument(Preview: Boolean);",
            "postdocument"
        )
        .is_some());
    }
}
