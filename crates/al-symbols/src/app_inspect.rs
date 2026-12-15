//! `.app` package inspection and extraction.
//!
//! Unlike `app_reader`, this module exposes every archive entry for inspection.
//!
//! A `.app` is a `NAVX` header followed by an OPC/ZIP archive. Cloud-targeted
//! packages contain AL source, symbols, and metadata rather than compiled IL.

use std::io::{Cursor, Read, Write};
use std::path::Path;

use zip::ZipArchive;

use super::app_reader::{find_zip_offset, AppReaderError, MAX_APP_FILE_SIZE, MAX_ARCHIVE_ENTRIES};

const NAVX_MAGIC: &[u8; 4] = b"NAVX";

/// Max bytes peeked from each entry to classify its content.
const PEEK_LEN: usize = 8;

/// Extracting all package contents is an explicit inspection operation, but it
/// still needs a total expansion ceiling: a small ZIP can otherwise fan out to
/// terabytes even when every individual entry is below the per-entry cap.
const MAX_TOTAL_EXTRACTED_BYTES: u64 = 1024 * 1024 * 1024;

/// Best-effort classification of a `.app` archive entry from its name + leading
/// bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AppEntryKind {
    AlSource,
    /// JSON (e.g. `SymbolReference.json`).
    Json,
    /// XML (manifest, entitlements, media listing, doc comments).
    Xml,
    /// A .NET assembly (PE/`MZ`) - indicates compiled code in the package.
    DotNetAssembly,
    Other,
}

/// One entry inside a `.app` archive.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppEntry {
    /// Full path of the entry within the archive.
    pub name: String,
    /// Uncompressed size in bytes.
    pub size: u64,
    /// Compressed size in bytes.
    pub compressed_size: u64,
    pub kind: AppEntryKind,
}

impl AppEntry {
    fn classify(name: &str, head: &[u8]) -> AppEntryKind {
        if head.starts_with(b"MZ") {
            return AppEntryKind::DotNetAssembly;
        }
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".al") {
            AppEntryKind::AlSource
        } else if lower.ends_with(".json") {
            AppEntryKind::Json
        } else if lower.ends_with(".xml") {
            AppEntryKind::Xml
        } else {
            // Fall back to a content sniff for extension-less entries.
            let trimmed = strip_bom(head);
            match trimmed.first() {
                Some(b'{') | Some(b'[') => AppEntryKind::Json,
                Some(b'<') => AppEntryKind::Xml,
                _ => AppEntryKind::Other,
            }
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppContents {
    /// Byte offset where the ZIP payload starts (size of the NAVX header).
    pub navx_header_len: usize,
    pub entries: Vec<AppEntry>,
}

impl AppContents {
    /// True when the package carries compiled .NET code (a runtime/server
    /// package), as opposed to an `alc` source package (source + symbols).
    pub fn has_compiled_code(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.kind == AppEntryKind::DotNetAssembly)
    }

    pub fn has_source(&self) -> bool {
        self.entries
            .iter()
            .any(|e| e.kind == AppEntryKind::AlSource)
    }
}

fn strip_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// ZIP archive borrowing the `.app` byte buffer (after the NAVX header).
type AppArchive<'a> = ZipArchive<Cursor<&'a [u8]>>;

fn open_archive(data: &[u8]) -> Result<(usize, AppArchive<'_>), AppReaderError> {
    if data.len() as u64 > MAX_APP_FILE_SIZE {
        return Err(AppReaderError::TooLarge(data.len() as u64));
    }
    if data.len() < 4 {
        return Err(AppReaderError::TooSmall(data.len()));
    }
    if &data[0..4] != NAVX_MAGIC {
        return Err(AppReaderError::NotNavx);
    }
    super::app_reader::reject_oversized_archive(data, &mut Cursor::new(data))?;
    let offset = find_zip_offset(data).ok_or(AppReaderError::NoZipSignature)?;
    let archive = ZipArchive::new(Cursor::new(&data[offset..]))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(AppReaderError::TooManyEntries(archive.len()));
    }
    Ok((offset, archive))
}

pub fn list_app_entries(data: &[u8]) -> Result<AppContents, AppReaderError> {
    let (offset, mut archive) = open_archive(data)?;
    let mut entries = Vec::with_capacity(archive.len());
    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let name = file.name()?.to_string();
        let size = file.size();
        let compressed_size = file.compressed_size();
        let mut head = [0u8; PEEK_LEN];
        let n = file.read(&mut head)?;
        entries.push(AppEntry {
            name: name.clone(),
            size,
            compressed_size,
            kind: AppEntry::classify(&name, &head[..n]),
        });
    }
    Ok(AppContents {
        navx_header_len: offset,
        entries,
    })
}

/// The bytes of the entry `name`.
pub fn read_app_entry(data: &[u8], name: &str) -> Result<Vec<u8>, AppReaderError> {
    let (_, mut archive) = open_archive(data)?;
    let file = archive.by_name(name)?;
    let mut bytes = Vec::new();
    file.take(MAX_APP_FILE_SIZE + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_APP_FILE_SIZE {
        return Err(AppReaderError::EntryTooLarge {
            name: name.to_string(),
            size: bytes.len() as u64,
            limit: MAX_APP_FILE_SIZE,
        });
    }
    Ok(bytes)
}

pub fn list_app_file(path: &Path) -> Result<AppContents, AppReaderError> {
    let size = std::fs::metadata(path)?.len();
    if size > MAX_APP_FILE_SIZE {
        return Err(AppReaderError::TooLarge(size));
    }
    let data = std::fs::read(path)?;
    list_app_entries(&data)
}

/// Extract every entry of a `.app` into `dest_dir`, returning the contents
/// listing. Entry paths are sanitised against directory traversal (a malicious
/// `.app` cannot write outside `dest_dir`).
pub fn extract_app(data: &[u8], dest_dir: &Path) -> Result<AppContents, AppReaderError> {
    let (offset, mut archive) = open_archive(data)?;
    let mut entries = Vec::with_capacity(archive.len());
    let mut total_extracted = 0u64;
    std::fs::create_dir_all(dest_dir)?;
    let canonical_dest = std::fs::canonicalize(dest_dir)?;

    for i in 0..archive.len() {
        let mut file = archive.by_index(i)?;
        let name = file.name()?.to_string();
        let Some(rel) = safe_join(dest_dir, &name) else {
            tracing::warn!(entry = %name, "skipping .app entry with unsafe path");
            continue;
        };
        let size = file.size();
        let compressed_size = file.compressed_size();
        if size > MAX_APP_FILE_SIZE {
            return Err(AppReaderError::EntryTooLarge {
                name,
                size,
                limit: MAX_APP_FILE_SIZE,
            });
        }
        total_extracted =
            total_extracted
                .checked_add(size)
                .ok_or(AppReaderError::ArchiveExpandedTooLarge {
                    size: u64::MAX,
                    limit: MAX_TOTAL_EXTRACTED_BYTES,
                })?;
        if total_extracted > MAX_TOTAL_EXTRACTED_BYTES {
            return Err(AppReaderError::ArchiveExpandedTooLarge {
                size: total_extracted,
                limit: MAX_TOTAL_EXTRACTED_BYTES,
            });
        }

        if file.is_dir() {
            ensure_safe_directory(dest_dir, &rel, &name)?;
            let canonical = std::fs::canonicalize(&rel)?;
            if !canonical.starts_with(&canonical_dest) {
                return Err(unsafe_entry_error(&name));
            }
            entries.push(AppEntry {
                name,
                size,
                compressed_size,
                kind: AppEntryKind::Other,
            });
            continue;
        }

        if let Some(parent) = rel.parent() {
            ensure_safe_directory(dest_dir, parent, &name)?;
            // Lexical path checks alone are insufficient when the destination
            // already contains a symlink. Resolve the parent before writing so
            // an archive cannot escape through a pre-existing link.
            let canonical_parent = std::fs::canonicalize(parent)?;
            if !canonical_parent.starts_with(&canonical_dest) {
                return Err(unsafe_entry_error(&name));
            }
        }

        let tmp_path = crate::temp_path::beside(&rel, "entry");
        let extraction = (|| -> Result<(AppEntryKind, u64), AppReaderError> {
            let mut output = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?;
            let mut head = [0u8; PEEK_LEN];
            let head_len = file.read(&mut head)?;
            output.write_all(&head[..head_len])?;
            let copied = std::io::copy(
                &mut file.take(MAX_APP_FILE_SIZE.saturating_sub(head_len as u64) + 1),
                &mut output,
            )?;
            let actual_size = head_len as u64 + copied;
            if actual_size > MAX_APP_FILE_SIZE {
                return Err(AppReaderError::EntryTooLarge {
                    name: name.clone(),
                    size: actual_size,
                    limit: MAX_APP_FILE_SIZE,
                });
            }
            output.flush()?;
            output.sync_all()?;
            Ok((AppEntry::classify(&name, &head[..head_len]), actual_size))
        })();

        let (kind, actual_size) = match extraction {
            Ok(result) => result,
            Err(error) => {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(error);
            }
        };
        total_extracted = total_extracted
            .checked_sub(size)
            .and_then(|total| total.checked_add(actual_size))
            .ok_or(AppReaderError::ArchiveExpandedTooLarge {
                size: u64::MAX,
                limit: MAX_TOTAL_EXTRACTED_BYTES,
            })?;
        if total_extracted > MAX_TOTAL_EXTRACTED_BYTES {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(AppReaderError::ArchiveExpandedTooLarge {
                size: total_extracted,
                limit: MAX_TOTAL_EXTRACTED_BYTES,
            });
        }
        if let Err(error) = std::fs::rename(&tmp_path, &rel) {
            if rel.exists() {
                std::fs::remove_file(&rel)?;
                std::fs::rename(&tmp_path, &rel)?;
            } else {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(error.into());
            }
        }
        entries.push(AppEntry {
            name,
            size,
            compressed_size,
            kind,
        });
    }
    Ok(AppContents {
        navx_header_len: offset,
        entries,
    })
}

fn ensure_safe_directory(base: &Path, directory: &Path, entry: &str) -> Result<(), AppReaderError> {
    let relative = directory
        .strip_prefix(base)
        .map_err(|_| unsafe_entry_error(entry))?;
    let mut current = base.to_path_buf();
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            return Err(unsafe_entry_error(entry));
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(unsafe_entry_error(entry));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn unsafe_entry_error(name: &str) -> AppReaderError {
    AppReaderError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("archive entry escapes extraction directory: {name}"),
    ))
}

/// Join an archive entry name under `base`, rejecting absolute paths and any
/// component that would escape `base` (`..`). Returns `None` for unsafe names.
///
/// Dropping `Component::Prefix` is what stops a Windows drive-relative name
/// such as `C:evil.app`, which `PathBuf::push` would otherwise let replace the
/// whole path.
pub(crate) fn safe_join(base: &Path, entry: &str) -> Option<std::path::PathBuf> {
    use std::path::Component;
    let candidate = Path::new(entry);
    let mut out = base.to_path_buf();
    for comp in candidate.components() {
        match comp {
            Component::Normal(part) => out.push(part),
            // Strip leading slashes / drive prefixes; reject traversal.
            Component::RootDir | Component::Prefix(_) | Component::CurDir => {}
            Component::ParentDir => return None,
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Cursor, Write};
    use zip::write::SimpleFileOptions;

    fn make_app(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut data = Vec::new();
        data.extend_from_slice(b"NAVX");
        data.extend_from_slice(&1u32.to_le_bytes());
        data.extend_from_slice(&[0u8; 32]); // 40-byte header

        let mut zip_buf = Vec::new();
        {
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut zip_buf));
            let opts =
                SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
            for (name, bytes) in entries {
                zip.start_file(*name, opts).unwrap();
                zip.write_all(bytes).unwrap();
            }
            zip.finish().unwrap();
        }
        data.extend_from_slice(&zip_buf);
        data
    }

    #[test]
    fn lists_all_entries_with_classification() {
        let data = make_app(&[
            ("NavxManifest.xml", b"<?xml version=\"1.0\"?><Package/>"),
            ("src/Hello.al", b"codeunit 50100 X { }"),
            ("SymbolReference.json", b"{\"Tables\":[]}"),
            ("logo.png", b"\x89PNG\r\n\x1a\n"),
        ]);
        let contents = list_app_entries(&data).unwrap();
        assert_eq!(contents.navx_header_len, 40);
        assert_eq!(contents.entries.len(), 4);

        let by_name = |n: &str| contents.entries.iter().find(|e| e.name == n).unwrap().kind;
        assert_eq!(by_name("NavxManifest.xml"), AppEntryKind::Xml);
        assert_eq!(by_name("src/Hello.al"), AppEntryKind::AlSource);
        assert_eq!(by_name("SymbolReference.json"), AppEntryKind::Json);
        assert_eq!(by_name("logo.png"), AppEntryKind::Other);

        assert!(contents.has_source());
        assert!(!contents.has_compiled_code());
    }

    #[test]
    fn detects_compiled_assembly() {
        let data = make_app(&[("CompiledLogic.dll", b"MZ\x90\x00\x03\x00\x00\x00")]);
        let contents = list_app_entries(&data).unwrap();
        assert_eq!(contents.entries[0].kind, AppEntryKind::DotNetAssembly);
        assert!(contents.has_compiled_code());
        assert!(!contents.has_source());
    }

    #[test]
    fn extract_writes_files_and_rejects_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let data = make_app(&[
            ("src/Hello.al", b"codeunit 50100 X { }"),
            ("../escape.txt", b"nope"),
        ]);
        let contents = extract_app(&data, dir.path()).unwrap();
        // The traversal entry is skipped, the safe one is written.
        assert!(dir.path().join("src/Hello.al").is_file());
        assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
        assert!(contents.entries.iter().any(|e| e.name == "src/Hello.al"));
    }

    #[test]
    fn rejects_non_navx() {
        let err = list_app_entries(b"PK\x03\x04not-navx").unwrap_err();
        assert!(matches!(err, AppReaderError::NotNavx));
    }

    #[cfg(unix)]
    #[test]
    fn extraction_rejects_preexisting_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        symlink(outside.path(), root.path().join("linked")).unwrap();
        let data = make_app(&[("linked/escape.al", b"codeunit 50100 Escape { }")]);

        let error = extract_app(&data, root.path()).unwrap_err();
        assert!(matches!(error, AppReaderError::Io(_)));
        assert!(!outside.path().join("escape.al").exists());
    }
}
