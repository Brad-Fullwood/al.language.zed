//! Differences between two `.app` packages built from one project.
//!
//! Compares the entry names, `NavxManifest.xml`, `SymbolReference.json` and the
//! project files packed as they are: images, report layouts and resources.
//! Values a compiler makes up for each run are left out: the build time and
//! compiler version, and the order in which source and resource files were found.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use quick_xml::events::{BytesStart, Event};
use serde_json::Value;

use crate::app_inspect::{list_app_entries, read_app_entry};
use crate::app_reader::AppReaderError;
use crate::manifest::ManifestError;

/// The part of the package a difference is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PackagePart {
    Entries,
    Manifest,
    Symbols,
    Files,
}

/// One value that the two packages do not share. `None` is a value that the
/// package does not have.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackageDifference {
    pub part: PackagePart,
    /// Entry name, manifest attribute (`App/@Target`) or symbol file member
    /// (`Codeunits[Sales]/Methods[Post]/Parameters[Rec]/TypeDefinition/Temporary`).
    pub path: String,
    pub left: Option<String>,
    pub right: Option<String>,
}

/// Manifest attributes that differ between two runs of one compiler.
const RUN_ATTRIBUTES: [&str; 2] = ["Build/@Timestamp", "Build/@CompilerVersion"];

/// The folders of a package whose entries are files of the project.
const PROJECT_FILES: [&str; 4] = ["logo/", "media/", "layout/", "resources/"];

/// The differences between the packages, in the order entries, manifest,
/// symbols, files. An empty list means that the compared parts are equal.
pub fn compare_apps(left: &[u8], right: &[u8]) -> Result<Vec<PackageDifference>, AppReaderError> {
    let mut differences = Vec::new();
    let (names, other_names) = (entry_names(left)?, entry_names(right)?);
    for name in names.union(&other_names) {
        let present = |set: &BTreeSet<String>| set.contains(name).then(|| "present".to_string());
        push(
            &mut differences,
            PackagePart::Entries,
            name,
            present(&names),
            present(&other_names),
        );
    }

    let manifest = |app| manifest_values(&read_app_entry(app, "NavxManifest.xml")?);
    let (values, other_values) = (manifest(left)?, manifest(right)?);
    for path in values
        .keys()
        .chain(other_values.keys())
        .collect::<BTreeSet<_>>()
    {
        push(
            &mut differences,
            PackagePart::Manifest,
            path,
            values.get(path).cloned(),
            other_values.get(path).cloned(),
        );
    }

    let symbols = |app| -> Result<Value, AppReaderError> {
        let bytes = read_app_entry(app, "SymbolReference.json")?;
        Ok(serde_json::from_slice(
            bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes),
        )?)
    };
    compare_values(
        "",
        true,
        Some(&symbols(left)?),
        Some(&symbols(right)?),
        &mut differences,
    );

    for name in names.intersection(&other_names) {
        let values = |app| -> Result<Option<String>, AppReaderError> {
            Ok(if PROJECT_FILES.iter().any(|part| name.starts_with(part)) {
                Some(content_label(&read_app_entry(app, name)?))
            } else if name == "PackagedResources.json" {
                Some(packaged_resources(&read_app_entry(app, name)?)?)
            } else {
                None
            })
        };
        push(
            &mut differences,
            PackagePart::Files,
            name,
            values(left)?,
            values(right)?,
        );
    }
    Ok(differences)
}

/// Size and hash of a file, short enough to show.
fn content_label(bytes: &[u8]) -> String {
    use sha2::Digest;
    let hash: String = sha2::Sha256::digest(bytes)
        .iter()
        .take(8)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{} bytes, SHA-256 {hash}", bytes.len())
}

/// The listed resources, sorted by name.
fn packaged_resources(bytes: &[u8]) -> Result<String, AppReaderError> {
    let list: Value = serde_json::from_slice(bytes)?;
    let mut items: Vec<String> = list["PackagedResources"]
        .as_array()
        .into_iter()
        .flatten()
        .map(Value::to_string)
        .collect();
    items.sort();
    Ok(items.join(", "))
}

fn push(
    out: &mut Vec<PackageDifference>,
    part: PackagePart,
    path: &str,
    left: Option<String>,
    right: Option<String>,
) {
    if left != right {
        out.push(PackageDifference {
            part,
            path: path.to_string(),
            left,
            right,
        });
    }
}

fn entry_names(app: &[u8]) -> Result<BTreeSet<String>, AppReaderError> {
    Ok(list_app_entries(app)?
        .entries
        .into_iter()
        .map(|entry| entry.name)
        .collect())
}

/// The attributes of a manifest by path below the root element. An element
/// that repeats in its parent has its number, such as `Dependencies/Dependency[2]`.
/// An element without attributes has an empty value.
fn manifest_values(xml: &[u8]) -> Result<BTreeMap<String, String>, AppReaderError> {
    fn add(
        element: &BytesStart<'_>,
        parents: &[String],
        seen: &mut HashMap<String, usize>,
        values: &mut BTreeMap<String, String>,
    ) -> Result<String, ManifestError> {
        let name = String::from_utf8_lossy(element.local_name().as_ref()).into_owned();
        // The root element has no place in a path.
        let path = match parents {
            [] => String::new(),
            [.., parent] if parent.is_empty() => name,
            [.., parent] => format!("{parent}/{name}"),
        };
        let count = seen.entry(path.clone()).or_default();
        *count += 1;
        let path = match *count {
            1 => path,
            count => format!("{path}[{count}]"),
        };
        let mut attributes = 0;
        for attribute in element.attributes() {
            let attribute =
                attribute.map_err(|error| ManifestError::InvalidAttribute(error.to_string()))?;
            let key = String::from_utf8_lossy(attribute.key.local_name().as_ref()).into_owned();
            let value = attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(ManifestError::Xml)?;
            values.insert(format!("{path}/@{key}"), value.into_owned());
            attributes += 1;
        }
        if attributes == 0 && !path.is_empty() {
            values.insert(path.clone(), String::new());
        }
        Ok(path)
    }

    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut values = BTreeMap::new();
    let mut seen = HashMap::new();
    let mut parents = Vec::new();
    let mut buffer = Vec::new();
    loop {
        match reader
            .read_event_into(&mut buffer)
            .map_err(ManifestError::Xml)?
        {
            Event::Start(element) => {
                let path = add(&element, &parents, &mut seen, &mut values)?;
                parents.push(path);
            }
            Event::Empty(element) => {
                add(&element, &parents, &mut seen, &mut values)?;
            }
            Event::End(_) => {
                parents.pop();
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    values.retain(|path, _| !RUN_ATTRIBUTES.contains(&path.as_str()));
    Ok(values)
}

/// `groups` is set for the root and the namespaces, whose arrays list objects
/// in the order the compiler found the files.
fn compare_values(
    path: &str,
    groups: bool,
    left: Option<&Value>,
    right: Option<&Value>,
    out: &mut Vec<PackageDifference>,
) {
    if left == right {
        return;
    }
    match (left, right) {
        (Some(Value::Object(a)), Some(Value::Object(b))) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let path = match path {
                    "" => key.clone(),
                    path => format!("{path}/{key}"),
                };
                match (a.get(key), b.get(key)) {
                    (Some(Value::Array(a)), Some(Value::Array(b))) => {
                        compare_lists(&path, groups, key == "Namespaces", a, b, out);
                    }
                    (a, b) => compare_values(&path, false, a, b, out),
                }
            }
        }
        (Some(Value::Array(a)), Some(Value::Array(b))) => {
            compare_lists(path, false, false, a, b, out);
        }
        (left, right) => push(
            out,
            PackagePart::Symbols,
            path,
            left.map(shown),
            right.map(shown),
        ),
    }
}

/// Items pair up by name, so that one missing item is one difference. Items
/// without a usable name pair up by position.
fn compare_lists(
    path: &str,
    any_order: bool,
    namespaces: bool,
    left: &[Value],
    right: &[Value],
    out: &mut Vec<PackageDifference>,
) {
    let Some((a, b)) = item_keys(left).zip(item_keys(right)) else {
        for at in 0..left.len().max(right.len()) {
            let path = format!("{path}[{at}]");
            compare_values(&path, false, left.get(at), right.get(at), out);
        }
        return;
    };
    // An overload needs its id, and only when one list has overloads.
    let names_are_unique = |keys: &[(String, String)]| {
        keys.iter()
            .map(|(name, _)| name)
            .collect::<BTreeSet<_>>()
            .len()
            == keys.len()
    };
    let by_name = names_are_unique(&a) && names_are_unique(&b);
    let label = |(name, id): &(String, String)| match by_name {
        true => name.clone(),
        false => format!("{name}, {id}"),
    };
    let (a, b): (Vec<_>, Vec<_>) = (a.iter().map(label).collect(), b.iter().map(label).collect());
    let (by_label, other_by_label): (HashMap<_, _>, HashMap<_, _>) =
        (a.iter().zip(left).collect(), b.iter().zip(right).collect());
    let before = out.len();
    for label in a
        .iter()
        .chain(b.iter().filter(|label| !by_label.contains_key(label)))
    {
        compare_values(
            &format!("{path}[{label}]"),
            namespaces,
            by_label.get(label).copied(),
            other_by_label.get(label).copied(),
            out,
        );
    }
    if !any_order && out.len() == before && a != b {
        push(
            out,
            PackagePart::Symbols,
            path,
            Some(a.join(", ")),
            Some(b.join(", ")),
        );
    }
}

/// `(name, id)` of each item, when every item has a name and no pair repeats.
fn item_keys(items: &[Value]) -> Option<Vec<(String, String)>> {
    let keys = items
        .iter()
        .map(|item| {
            let name = item.get("Name")?.as_str()?.to_string();
            Some((name, item.get("Id").map(shown).unwrap_or_default()))
        })
        .collect::<Option<Vec<_>>>()?;
    let unique = keys.iter().collect::<BTreeSet<_>>().len() == keys.len();
    unique.then_some(keys)
}

fn shown(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Array(items) => format!("list of {}", items.len()),
        Value::Object(_) => "present".to_string(),
        value => value.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const MANIFEST: &str = r#"<?xml version="1.0"?>
<Package xmlns="http://schemas.microsoft.com/navx/2015/manifest">
  <App Id="1" Target="Cloud" />
  <Dependencies><Dependency Id="2" /><Dependency Id="3" /></Dependencies>
  <Build Timestamp="2026-01-01" CompilerVersion="18" />
</Package>"#;

    fn app(manifest: &str, symbols: &Value, entries: &[&str]) -> Vec<u8> {
        let entries: Vec<_> = entries.iter().map(|name| (*name, "")).collect();
        app_with(manifest, symbols, &entries)
    }

    fn app_with(manifest: &str, symbols: &Value, entries: &[(&str, &str)]) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let symbols = format!("\u{feff}{symbols}");
        let fixed = [
            ("NavxManifest.xml", manifest),
            ("SymbolReference.json", symbols.as_str()),
        ];
        for (name, text) in fixed.into_iter().chain(entries.iter().copied()) {
            zip.start_file(name, options).unwrap();
            zip.write_all(text.as_bytes()).unwrap();
        }
        let mut bytes = b"NAVX".to_vec();
        bytes.resize(40, 0);
        bytes.extend(zip.finish().unwrap().into_inner());
        bytes
    }

    fn described(left: &[u8], right: &[u8]) -> Vec<String> {
        compare_apps(left, right)
            .unwrap()
            .into_iter()
            .map(|difference| {
                let side = |value: Option<String>| value.unwrap_or_else(|| "-".to_string());
                format!(
                    "{:?} {}: {} | {}",
                    difference.part,
                    difference.path,
                    side(difference.left),
                    side(difference.right)
                )
            })
            .collect()
    }

    #[test]
    fn run_values_and_file_order_are_no_difference() {
        let left = serde_json::json!({
            "Codeunits": [{ "Id": 1, "Name": "A" }, { "Id": 2, "Name": "B" }],
            "Namespaces": [{ "Name": "N", "Tables": [{ "Name": "T" }, { "Name": "U" }] }],
        });
        let right = serde_json::json!({
            "Codeunits": [{ "Id": 2, "Name": "B" }, { "Id": 1, "Name": "A" }],
            "Namespaces": [{ "Name": "N", "Tables": [{ "Name": "U" }, { "Name": "T" }] }],
        });
        let later = MANIFEST
            .replace("2026-01-01", "2027")
            .replace("\"18\"", "\"19\"");
        assert_eq!(
            described(&app(MANIFEST, &left, &[]), &app(&later, &right, &[])),
            Vec::<String>::new()
        );
    }

    #[test]
    fn packed_files_are_compared_by_content() {
        let list = |names: [&str; 2], public: bool| {
            let items = names.map(|name| serde_json::json!({ "Name": name, "IsPublic": public }));
            serde_json::json!({ "PackagedResources": items }).to_string()
        };
        let package = |text: &str, list: &str| {
            let entries = [("resources/a.txt", text), ("PackagedResources.json", list)];
            app_with(MANIFEST, &Value::Null, &entries)
        };
        let first = package("one", &list(["a.txt", "b.txt"], true));
        let reordered = package("one", &list(["b.txt", "a.txt"], true));
        assert_eq!(described(&first, &reordered), Vec::<String>::new());

        let changed = described(&first, &package("two!", &list(["a.txt", "b.txt"], false)));
        assert_eq!(changed.len(), 2, "{changed:?}");
        assert!(changed[0].starts_with("Files PackagedResources.json: "));
        assert!(changed[1].starts_with("Files resources/a.txt: 3 bytes, SHA-256 "));
        assert!(changed[1].contains(" | 4 bytes, SHA-256 "));
    }

    #[test]
    fn each_difference_names_its_place() {
        let left = serde_json::json!({ "Codeunits": [{ "Name": "A", "Methods": [
            { "Name": "Get", "Id": 7, "Parameters": [{ "Name": "Rec", "TypeDefinition": { "Name": "Record" } }] },
            { "Name": "Over", "Id": 8 },
            { "Name": "Same", "Id": 10 }, { "Name": "Same", "Id": 11 }
        ], "Values": [1, 2] }], "Tables": [{ "Name": "T", "Fields": [{ "Name": "F" }, { "Name": "G" }] }] });
        let right = serde_json::json!({ "Codeunits": [{ "Name": "A", "Methods": [
            { "Name": "Get", "Id": 7, "Parameters": [{ "Name": "Rec", "TypeDefinition": { "Name": "Record", "Temporary": true } }] },
            { "Name": "Same", "Id": 10 }, { "Name": "Same", "Id": 12 }
        ], "Values": [1, 3] }], "Tables": [{ "Name": "T", "Fields": [{ "Name": "G" }, { "Name": "F" }] }] });
        let manifest = MANIFEST
            .replace("Cloud", "OnPrem")
            .replace("<Dependency Id=\"3\" />", "<Dependency Id=\"4\" />");
        assert_eq!(
            described(
                &app(MANIFEST, &left, &["src/A B.al"]),
                &app(&manifest, &right, &["src/A%20B.al"])
            ),
            [
                "Entries src/A B.al: present | -",
                "Entries src/A%20B.al: - | present",
                "Manifest App/@Target: Cloud | OnPrem",
                "Manifest Dependencies/Dependency[2]/@Id: 3 | 4",
                "Symbols Codeunits[A]/Methods[Get, 7]/Parameters[Rec]/TypeDefinition/Temporary: - | true",
                "Symbols Codeunits[A]/Methods[Over, 8]: present | -",
                "Symbols Codeunits[A]/Methods[Same, 11]: present | -",
                "Symbols Codeunits[A]/Methods[Same, 12]: - | present",
                "Symbols Codeunits[A]/Values[1]: 2 | 3",
                "Symbols Tables[T]/Fields: F, G | G, F",
            ]
        );
    }
}
