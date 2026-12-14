//! The procedures a rename must change together because they declare or
//! implement one interface method.
//!
//! A call through a variable of an interface type binds to the interface
//! method, and a call through a codeunit variable binds to the codeunit's
//! procedure. AL requires every object that implements the interface to keep
//! a procedure with the method's name and signature, so renaming one side
//! alone breaks the build. [`interface_family`] finds every declaration of
//! that method: the interface methods (also through `extends`) and the
//! matching procedure of each workspace object that implements one of them.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use url::Url;

use super::{BindKey, RenameError};
use crate::queries::code_actions::contains_identifier_ignore_ascii_case;
use crate::queries::{Position, Range};
use al_workspace::Workspace;

/// One parameter as the signature match compares it: `var` and the type.
type Parameter = (bool, String);

/// A procedure declared in an object body.
struct Procedure {
    name: String,
    parameters: Vec<Parameter>,
    /// `local` or `internal`: such a procedure cannot implement an interface
    /// method.
    private: bool,
    key: BindKey,
}

/// One top-level object of a workspace file.
struct Object {
    path: PathBuf,
    /// The object keyword in lowercase: `codeunit`, `interface`, `enum`.
    keyword: String,
    name: String,
    /// Lowercase names after `implements`, and for an interface after
    /// `extends`.
    implements: Vec<String>,
    procedures: Vec<Procedure>,
    /// Whether the parse of the object holds a syntax error.
    has_error: bool,
}

impl Object {
    fn is_interface(&self) -> bool {
        self.keyword == "interface"
    }

    fn matching(&self, name: &str, parameters: &[Parameter]) -> Option<&Procedure> {
        self.procedures.iter().find(|procedure| {
            !procedure.private
                && procedure.name.eq_ignore_ascii_case(name)
                && procedure.parameters == parameters
        })
    }
}

/// The procedure whose name starts at `decl`, and the object that declares
/// it. `None` when `decl` is not the name of a procedure.
pub(super) struct Target {
    name: String,
    parameters: Vec<Parameter>,
    private: bool,
    object_key: (PathBuf, String),
}

/// The declarations that a rename of the procedure at `decl` changes,
/// `decl` included. Only `decl` when the procedure implements no interface
/// method of the workspace.
///
/// Refuses the rename when one of the methods comes from a package, which
/// cannot be edited, and when an object that implements one of the
/// interfaces has a syntax error and no matching procedure, since its
/// declaration cannot be found.
pub(super) fn interface_family(
    workspace: &Workspace,
    decl: &BindKey,
) -> Result<Vec<BindKey>, RenameError> {
    let mut keys = vec![decl.clone()];
    let objects = workspace_objects(workspace, decl);
    let Some(target) = target_at(&objects, decl) else {
        return Ok(keys);
    };
    if target.private {
        return Ok(keys);
    }
    let Some(own) = objects
        .iter()
        .find(|object| (object.path.clone(), object.name.to_lowercase()) == target.object_key)
    else {
        return Ok(keys);
    };

    // The interfaces whose method this procedure declares or implements.
    let mut interfaces: BTreeSet<String> = BTreeSet::new();
    if own.is_interface() {
        interfaces.insert(own.name.to_lowercase());
    }
    let mut implementers: HashSet<(PathBuf, String)> = HashSet::new();
    if !own.is_interface() {
        implementers.insert(target.object_key.clone());
    }
    loop {
        let before = (interfaces.len(), implementers.len());
        for object in objects.iter().filter(|object| {
            implementers.contains(&(object.path.clone(), object.name.to_lowercase()))
        }) {
            for interface in ancestors(&objects, &object.implements) {
                if let Some(refusal) = package_interface_method(
                    workspace,
                    &interface,
                    &target.name,
                    &target.parameters,
                ) {
                    return Err(refusal);
                }
                let declares = objects.iter().any(|candidate| {
                    candidate.is_interface()
                        && candidate.name.eq_ignore_ascii_case(&interface)
                        && candidate
                            .matching(&target.name, &target.parameters)
                            .is_some()
                });
                if declares {
                    interfaces.insert(interface);
                }
            }
        }
        for object in objects.iter().filter(|object| !object.is_interface()) {
            let implemented = ancestors(&objects, &object.implements);
            if implemented.iter().any(|name| interfaces.contains(name)) {
                implementers.insert((object.path.clone(), object.name.to_lowercase()));
            }
        }
        if (interfaces.len(), implementers.len()) == before {
            break;
        }
    }
    if interfaces.is_empty() {
        return Ok(keys);
    }

    for object in &objects {
        let member = if object.is_interface() {
            interfaces.contains(&object.name.to_lowercase())
        } else {
            implementers.contains(&(object.path.clone(), object.name.to_lowercase()))
        };
        if !member {
            continue;
        }
        match object.matching(&target.name, &target.parameters) {
            Some(procedure) => {
                if !keys.contains(&procedure.key) {
                    keys.push(procedure.key.clone());
                }
            }
            None if object.has_error => {
                return Err(RenameError::UnreadableImplementation {
                    procedure: target.name.clone(),
                    object: object.name.clone(),
                    path: object.path.display().to_string(),
                });
            }
            None => {}
        }
    }
    Ok(keys)
}

/// The objects of the family keyed by `keys`, for the collision check: the
/// name of each object that declares one of the keys and the procedures it
/// declares.
pub(super) fn check_collisions(
    workspace: &Workspace,
    decl: &BindKey,
    keys: &[BindKey],
    old_name: &str,
    new_name: &str,
) -> Result<(), RenameError> {
    if new_name.eq_ignore_ascii_case(old_name) {
        return Ok(());
    }
    let objects = workspace_objects(workspace, decl);
    for object in &objects {
        let Some(renamed) = object
            .procedures
            .iter()
            .find(|procedure| keys.contains(&procedure.key))
        else {
            continue;
        };
        if object.procedures.iter().any(|other| {
            other.name.eq_ignore_ascii_case(new_name) && other.parameters == renamed.parameters
        }) {
            return Err(RenameError::Collision {
                old_name: old_name.to_string(),
                new_name: new_name.to_string(),
                what: "procedure with the same parameters",
                scope: object.name.clone(),
            });
        }
    }
    Ok(())
}

/// The refusal for a method `name` with `parameters` of interface
/// `interface` when the interface comes from a package.
fn package_interface_method(
    workspace: &Workspace,
    interface: &str,
    name: &str,
    parameters: &[Parameter],
) -> Option<RenameError> {
    let short = interface.rsplit('.').next().unwrap_or(interface);
    workspace
        .symbols
        .get_by_name(short)
        .into_iter()
        .filter(|entry| {
            entry.kind == al_symbols::ObjectKind::Interface
                && !entry.synthetic
                && !al_symbols::source_availability::is_workspace_package(&entry.package)
        })
        .find(|entry| {
            entry.methods.iter().any(|method| {
                method.name.eq_ignore_ascii_case(name)
                    && method
                        .parameters
                        .iter()
                        .map(|parameter| (parameter.is_var, normalize_type(&parameter.type_name)))
                        .collect::<Vec<_>>()
                        == parameters
            })
        })
        .map(|entry| RenameError::InterfaceMethod {
            procedure: name.to_string(),
            interface: entry.name.clone(),
            package: entry.package.clone(),
        })
}

/// Whether a procedure of `object` with this name and number of parameters can
/// be a member of an interface the object implements, directly or through
/// `extends`. `current` is the document that holds `object` and `open` the
/// other open documents, which are read in place of their saved files.
///
/// An interface that is not found or has a syntax error can declare any
/// member, so the answer is then yes.
pub(in crate::queries) fn may_implement_interface_method(
    workspace: &Workspace,
    current: (&Url, &str, &tree_sitter::Tree),
    open: &HashMap<PathBuf, Arc<String>>,
    object: tree_sitter::Node<'_>,
    name: &str,
    parameters: usize,
) -> bool {
    let (url, text, tree) = current;
    let mut pending = clause_names(object, text.as_bytes(), &["implements"]);
    if pending.is_empty() {
        return false;
    }
    let sources = source_interfaces(workspace, url, text, tree, open);
    let mut seen = HashSet::new();
    while let Some(interface) = pending.pop() {
        if !seen.insert(interface.clone()) {
            continue;
        }
        let short = interface.rsplit('.').next().unwrap_or(&interface);
        let is_it = |candidate: &str| {
            let candidate = candidate.to_lowercase();
            candidate == interface || candidate == short
        };
        let mut found = false;
        for declared in sources.iter().filter(|declared| is_it(&declared.name)) {
            found = true;
            let required = declared.procedures.iter().any(|procedure| {
                procedure.name.eq_ignore_ascii_case(name)
                    && procedure.parameters.len() == parameters
            });
            if declared.has_error || required {
                return true;
            }
            pending.extend(declared.implements.iter().cloned());
        }
        for declared in workspace
            .symbols
            .get_by_kind(al_symbols::ObjectKind::Interface)
            .iter()
            .filter(|entry| {
                !entry.synthetic
                    && !al_symbols::source_availability::is_workspace_package(&entry.package)
                    && is_it(&entry.name)
            })
        {
            found = true;
            if declared.methods.iter().any(|method| {
                method.name.eq_ignore_ascii_case(name) && method.parameters.len() == parameters
            }) {
                return true;
            }
            pending.extend(
                declared
                    .extends
                    .iter()
                    .chain(&declared.implements)
                    .map(|base| base.to_lowercase()),
            );
        }
        if !found {
            return true;
        }
    }
    false
}

/// The interfaces the project's source declares, open documents first. A
/// cancelled request gets the ones read so far. The caller then finds an
/// interface missing or answers for a result nobody reads.
fn source_interfaces(
    workspace: &Workspace,
    url: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    open: &HashMap<PathBuf, Arc<String>>,
) -> Vec<Object> {
    let mentions_interface =
        |text: &str| contains_identifier_ignore_ascii_case(text.as_bytes(), b"interface");
    let mut objects = Vec::new();
    let current_path = url.to_file_path().unwrap_or_default();
    objects_of(&current_path, url, text, tree, &mut objects);
    for (path, _) in open.iter().filter(|(_, text)| mentions_interface(text)) {
        if al_project::cancel::cancelled() {
            break;
        }
        let Ok(url) = Url::from_file_path(path) else {
            continue;
        };
        if let Some((text, tree)) = al_source::parsing::get_or_parse(&workspace.documents, &url) {
            objects_of(path, &url, &text, &tree, &mut objects);
        }
    }
    let indexed: Vec<PathBuf> = workspace
        .file_index
        .files
        .iter()
        .filter(|entry| *entry.key() != current_path && !open.contains_key(entry.key()))
        .filter(|entry| mentions_interface(entry.value()))
        .map(|entry| entry.key().clone())
        .collect();
    for path in indexed {
        if al_project::cancel::cancelled() {
            break;
        }
        let (Ok(url), Some(entry)) = (
            Url::from_file_path(&path),
            workspace.file_index.cached_parse_entry(&path),
        ) else {
            continue;
        };
        objects_of(&path, &url, &entry.0, &entry.1, &mut objects);
    }
    objects.retain(Object::is_interface);
    objects
}

/// `names` and every interface of the workspace they extend, in lowercase.
fn ancestors(objects: &[Object], names: &[String]) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut pending: Vec<String> = names.to_vec();
    while let Some(name) = pending.pop() {
        if seen.contains(&name) {
            continue;
        }
        for object in objects
            .iter()
            .filter(|object| object.is_interface() && object.name.eq_ignore_ascii_case(&name))
        {
            pending.extend(object.implements.iter().cloned());
        }
        seen.push(name);
    }
    seen
}

fn target_at(objects: &[Object], decl: &BindKey) -> Option<Target> {
    objects.iter().find_map(|object| {
        object
            .procedures
            .iter()
            .find(|procedure| &procedure.key == decl)
            .map(|procedure| Target {
                name: procedure.name.clone(),
                parameters: procedure.parameters.clone(),
                private: procedure.private,
                object_key: (object.path.clone(), object.name.to_lowercase()),
            })
    })
}

/// The top-level objects of every workspace file. The file of `decl` is read
/// from the open document when there is one, the others from the file index,
/// as the rename edit reads them.
fn workspace_objects(workspace: &Workspace, decl: &BindKey) -> Vec<Object> {
    let decl_path = Url::parse(&decl.0)
        .ok()
        .and_then(|url| url.to_file_path().ok());
    let mut paths: Vec<PathBuf> = workspace
        .file_index
        .files
        .iter()
        .map(|entry| entry.key().clone())
        .collect();
    if let Some(path) = &decl_path {
        if !paths.contains(path) {
            paths.push(path.clone());
        }
    }
    paths.sort();
    let mut objects = Vec::new();
    for path in paths {
        let Ok(url) = Url::from_file_path(&path) else {
            continue;
        };
        let open = (decl_path.as_ref() == Some(&path))
            .then(|| al_source::parsing::get_or_parse(&workspace.documents, &url))
            .flatten()
            .map(|(text, tree)| Arc::new((text.to_string(), tree)));
        let Some(entry) = open.or_else(|| workspace.file_index.cached_parse_entry(&path)) else {
            continue;
        };
        objects_of(&path, &url, &entry.0, &entry.1, &mut objects);
    }
    objects
}

fn objects_of(
    path: &std::path::Path,
    url: &Url,
    text: &str,
    tree: &tree_sitter::Tree,
    objects: &mut Vec<Object>,
) {
    let source = text.as_bytes();
    let root = tree.root_node();
    let mut cursor = root.walk();
    for node in root.children(&mut cursor) {
        if node.kind() != "object_declaration" {
            continue;
        }
        let Some(keyword) = node
            .child_by_field_name("kind")
            .and_then(|kind| kind.utf8_text(source).ok())
        else {
            continue;
        };
        let Some(name) = node
            .child_by_field_name("name")
            .and_then(|name| al_syntax::node_text_clean(name, source))
        else {
            continue;
        };
        let keyword = keyword.to_ascii_lowercase();
        let clause = if keyword == "interface" {
            ["implements", "extends"].as_slice()
        } else {
            ["implements"].as_slice()
        };
        objects.push(Object {
            path: path.to_path_buf(),
            implements: clause_names(node, source, clause),
            procedures: procedures_of(node, url, text),
            has_error: node.has_error(),
            keyword,
            name,
        });
    }
}

/// The lowercase names after an `implements` (or another of `keywords`)
/// clause of `object`, with the names of a comma list that follow it.
fn clause_names(object: tree_sitter::Node, source: &[u8], keywords: &[&str]) -> Vec<String> {
    let mut names = Vec::new();
    let mut in_list = false;
    let mut cursor = object.walk();
    for child in object.children(&mut cursor) {
        match child.kind() {
            "implements_clause" => {
                let mut clause_cursor = child.walk();
                let parts: Vec<_> = child.children(&mut clause_cursor).collect();
                in_list = parts.iter().any(|part| {
                    part.kind() == "metadata_keyword"
                        && part.utf8_text(source).is_ok_and(|keyword| {
                            keywords
                                .iter()
                                .any(|want| keyword.eq_ignore_ascii_case(want))
                        })
                });
                if in_list {
                    names.extend(
                        parts
                            .iter()
                            .filter(|part| matches!(part.kind(), "name" | "name_or_keyword"))
                            .filter_map(|part| al_syntax::node_text_clean(*part, source)),
                    );
                }
            }
            "identifier" | "quoted_identifier" | "name" | "name_or_keyword" if in_list => {
                if let Some(name) = al_syntax::node_text_clean(child, source) {
                    names.push(name);
                }
            }
            "," => {}
            _ => in_list = false,
        }
    }
    names.iter().map(|name| name.to_lowercase()).collect()
}

fn procedures_of(object: tree_sitter::Node, url: &Url, text: &str) -> Vec<Procedure> {
    let source = text.as_bytes();
    let Some(body) = object.child_by_field_name("body") else {
        return Vec::new();
    };
    let mut procedures = Vec::new();
    let mut cursor = body.walk();
    for node in body.children(&mut cursor) {
        if node.kind() != "procedure_declaration" {
            continue;
        }
        let Some(name_node) = node.child_by_field_name("name") else {
            continue;
        };
        let Some(name) = al_syntax::node_text_clean(name_node, source) else {
            continue;
        };
        let start: Range = al_syntax::ts_range_to_syntax(&name_node.range(), source).into();
        let at: Position = start.start;
        let parameters = al_syntax::procedure_info(node, source)
            .map(|info| {
                info.parameters
                    .iter()
                    .map(|parameter| (parameter.is_var, normalize_type(&parameter.type_name)))
                    .collect()
            })
            .unwrap_or_default();
        procedures.push(Procedure {
            name,
            parameters,
            private: is_private(node, source),
            key: (url.to_string(), at.line, at.character),
        });
    }
    procedures
}

/// Whether a procedure is `local` or `internal`.
fn is_private(procedure: tree_sitter::Node, source: &[u8]) -> bool {
    let mut cursor = procedure.walk();
    let private = procedure.children(&mut cursor).any(|child| {
        child.kind() == "member_modifier"
            && child.utf8_text(source).is_ok_and(|modifier| {
                modifier.eq_ignore_ascii_case("local") || modifier.eq_ignore_ascii_case("internal")
            })
    });
    private
}

/// A parameter type as the signature match compares it: lowercase, no
/// quotes, single spaces, and an object name without its namespace, so
/// `Record "Sales Header"` from a package equals `Record "Sales Header"` or
/// `Record Microsoft.Sales."Sales Header"` in source.
pub(super) fn normalize_type(type_name: &str) -> String {
    let unquoted: String = type_name.chars().filter(|c| *c != '"').collect();
    let words: Vec<String> = unquoted
        .split_whitespace()
        .map(|word| word.to_lowercase())
        .collect();
    match words.split_first() {
        Some((first, rest)) if !rest.is_empty() => {
            let subtype = rest.join(" ");
            let subtype = subtype.rsplit('.').next().unwrap_or(&subtype).to_string();
            format!("{first} {subtype}")
        }
        _ => words.join(" "),
    }
}
