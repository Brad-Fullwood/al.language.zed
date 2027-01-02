//! The normal index keeps control names but drops actions, IDs and properties.
//! Read those trees only for declared packages targeted by page extensions.
use super::{packages_fingerprint, PackageStamp};
use crate::symbol_extract::EmitObject;
use crate::symbol_reference::{lookup, qualified_key, version_key, Resolver};
use al_symbols::model::{ObjectKind, SymbolPackage};
use al_syntax::IdentifierText;
use al_types::app_json::Dependency;
use serde::Deserialize;
use serde_json::Value;
use std::collections::HashMap;

#[derive(Clone, Default)]
pub(crate) struct DependencyPages {
    packages: Vec<(Dependency, PackageStamp)>,
    owners: HashMap<String, Option<usize>>,
}

pub(crate) type PageIndex = HashMap<String, Page>;

impl DependencyPages {
    pub(super) fn record(&mut self, pkg: &SymbolPackage, stamp: &PackageStamp) {
        let index = self.packages.len();
        self.packages.push((
            Dependency {
                id: pkg.app_id.trim_matches(['{', '}']).to_lowercase(),
                name: pkg.name.clone(),
                publisher: pkg.publisher.clone(),
                version: pkg.version.clone(),
            },
            stamp.clone(),
        ));
        for page in pkg
            .objects
            .iter()
            .filter(|o| o.kind == ObjectKind::Page && o.is_declared_object())
        {
            for key in std::iter::once(page.name.to_lowercase())
                .chain(qualified_key(&page.namespace, &page.name))
            {
                self.owners
                    .entry(key)
                    .and_modify(|owner| *owner = None)
                    .or_insert(Some(index));
            }
        }
    }

    pub(crate) fn load(
        &self,
        objects: &[EmitObject],
        resolver: &Resolver,
        dependencies: &[Dependency],
    ) -> PageIndex {
        let mut wanted = HashMap::<usize, HashMap<String, i32>>::new();
        for obj in objects.iter().filter(|o| {
            o.entry.kind == ObjectKind::PageExtension
                && (!o.control_changes.is_empty()
                    || o.action_changes
                        .iter()
                        .any(|ch| !crate::symbol_extract::is_move_keyword(&ch.kind)))
        }) {
            let Some(base) = &obj.entry.extends else {
                continue;
            };
            let key = base.unquote_identifier().to_lowercase();
            let Some(&Some(index)) = self.owners.get(&key) else {
                continue;
            };
            let Some(target) = lookup(resolver, ObjectKind::Page, &key) else {
                continue;
            };
            let (package, _) = &self.packages[index];
            if target.module_id.as_deref().is_some_and(|id| {
                id.trim_matches(['{', '}'])
                    .eq_ignore_ascii_case(&package.id)
            }) {
                wanted.entry(index).or_default().insert(key, target.id);
            }
        }
        let mut result = PageIndex::new();
        for (index, targets) in wanted {
            let (package, stamp) = &self.packages[index];
            let mut matches = dependencies.iter().filter(|d| d.id == package.id);
            let (Some(required), None) = (matches.next(), matches.next()) else {
                continue;
            };
            let path = &stamp.0;
            // A newer copy may have removed this page altogether.
            if self
                .packages
                .iter()
                .filter(|(p, _)| p.id == package.id)
                .count()
                != 1
            {
                continue;
            }
            if !package.name.eq_ignore_ascii_case(&required.name)
                || !package.publisher.eq_ignore_ascii_case(&required.publisher)
                || !matches!((version_key(&package.version), version_key(&required.version)), (Some(have), Some(need)) if have >= need)
                || !packages_fingerprint(std::slice::from_ref(path))
                    .is_ok_and(|fp| fp.0.first() == Some(stamp))
            {
                continue;
            }
            let Ok(symbols) = al_symbols::app_reader::read_symbol_projection::<Symbols>(path)
            else {
                continue;
            };
            if !symbols
                .app_id
                .trim_matches(['{', '}'])
                .eq_ignore_ascii_case(&package.id)
                || !symbols.name.eq_ignore_ascii_case(&package.name)
                || !symbols.publisher.eq_ignore_ascii_case(&package.publisher)
                || symbols.version != package.version
            {
                continue;
            }
            symbols.collect("", &targets, &mut result);
        }
        result
    }
}

#[derive(Deserialize, Default)]
#[serde(default, rename_all = "PascalCase")]
struct Symbols {
    app_id: String,
    publisher: String,
    version: String,
    name: String,
    pages: Vec<Page>,
    namespaces: Vec<Symbols>,
}

impl Symbols {
    fn collect(self, namespace: &str, targets: &HashMap<String, i32>, result: &mut PageIndex) {
        for page in self.pages {
            for key in std::iter::once(page.name.to_lowercase())
                .chain(qualified_key(namespace, &page.name))
            {
                if targets.get(&key) == Some(&page.id) {
                    result.insert(key, page.clone());
                }
            }
        }
        for child in self.namespaces {
            let path = qualified_key(namespace, &child.name).unwrap_or_else(|| child.name.clone());
            child.collect(&path, targets, result);
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub(crate) struct Page {
    id: i32,
    name: String,
    #[serde(default)]
    controls: Vec<Value>,
    #[serde(default)]
    actions: Vec<Value>,
}

impl Page {
    pub(crate) fn control(&self, name: &str) -> Option<&Value> {
        unique_member(&self.controls, "Controls", name)
    }

    pub(crate) fn control_name(&self, name: &str) -> Option<&str> {
        self.control(name)?["Name"].as_str()
    }

    pub(crate) fn action_name(&self, name: &str) -> Option<&str> {
        unique_member(&self.actions, "Actions", name)?["Name"].as_str()
    }
}

fn unique_member<'a>(tree: &'a [Value], children: &str, name: &str) -> Option<&'a Value> {
    let mut pending = vec![tree];
    let mut found = None;
    while let Some(nodes) = pending.pop() {
        for node in nodes {
            if node["Name"].as_str()?.eq_ignore_ascii_case(name) {
                if found.is_some() || node["Id"].as_i64()? <= 0 {
                    return None;
                }
                found = Some(node);
            }
            if let Some(nested) = node.get(children) {
                pending.push(nested.as_array()?.as_slice());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::AppManifest;
    use crate::package::write_app_package;
    use crate::project::{assemble_verified_sources, load_external_symbols_from_paths};
    use crate::symbol_extract::extract_objects;
    use al_types::app_json::AppJson;
    use serde_json::json;

    #[test]
    fn dependency_page_matches_alc_and_falls_back_without_unique_current_symbols() {
        // alc 18.1.43.24897, runtime 17.0. Compile base/Base.al, then ext/Ext.al
        // with the base .app in the package cache. Only its embedded symbols are needed.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base.app");
        let manifest = AppManifest::from_app_json(
            &serde_json::from_str(include_str!("../testdata/dependency_page/base/app.json"))
                .unwrap(),
            "18.1.43.24897",
            "2027-01-01T00:00:00Z",
        );
        let package = write_app_package(
            &[
                (
                    "NavxManifest.xml".into(),
                    manifest.to_navx_xml().into_bytes(),
                ),
                (
                    "SymbolReference.json".into(),
                    include_bytes!("../testdata/dependency_page/base/symbols.json").to_vec(),
                ),
            ],
            [1; 16],
        )
        .unwrap();
        std::fs::write(&path, &package).unwrap();
        let external = load_external_symbols_from_paths(std::slice::from_ref(&path)).unwrap();
        let app = AppJson::read(
            &serde_json::from_str(include_str!("../testdata/dependency_page/ext/app.json"))
                .unwrap(),
        )
        .0;
        let objects = extract_objects(
            include_str!("../testdata/dependency_page/ext/Ext.al"),
            "Ext.al",
        );
        let emit = |app: AppJson, symbols: &crate::symbol_reference::ExternalSymbols| {
            let (bytes, _) = assemble_verified_sources(
                app,
                "18.1.43.24897",
                "2027-01-01T00:00:00Z",
                &[],
                &objects,
                symbols,
                None,
            )
            .unwrap();
            let raw =
                al_symbols::app_inspect::read_app_entry(&bytes, "SymbolReference.json").unwrap();
            let text = al_types::regular_file::strip_utf8_bom(std::str::from_utf8(&raw).unwrap());
            serde_json::from_str::<Value>(text).unwrap()["PageExtensions"].clone()
        };
        let expected: Value =
            serde_json::from_str(include_str!("../testdata/dependency_page/ext/symbols.json"))
                .unwrap();
        assert_eq!(emit(app.clone(), &external), expected["PageExtensions"]);

        // The pre-resolution output remains the fallback, including the omitted move action.
        let before: Value =
            serde_json::from_str(include_str!("../testdata/dependency_page/ext/before.json"))
                .unwrap();
        let mut undeclared = app.clone();
        undeclared.dependencies.clear();
        assert_eq!(emit(undeclared, &external), before);
        let mut wrong_publisher = app.clone();
        wrong_publisher.dependencies[0].publisher = "Other".into();
        assert_eq!(emit(wrong_publisher, &external), before);
        let mut newer = app.clone();
        newer.dependencies[0].version = "2.0.0.0".into();
        assert_eq!(emit(newer, &external), before);
        let other = dir.path().join("other.app");
        std::fs::write(&other, &package).unwrap();
        let ambiguous = load_external_symbols_from_paths(&[path.clone(), other]).unwrap();
        assert_eq!(emit(app.clone(), &ambiguous), before);
        std::fs::write(path, b"replaced").unwrap();
        assert_eq!(emit(app, &external), before);
    }

    #[test]
    fn dependency_page_rejects_duplicate_nested_members() {
        let nodes = json!([{"Name":"A","Id":1,"Actions":[{"Name":"a","Id":2}]}]);
        assert!(unique_member(nodes.as_array().unwrap(), "Actions", "A").is_none());
    }
}
