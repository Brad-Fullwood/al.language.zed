//! Conservative native diagnostics for calls to obsolete procedures.
//!
//! AL permits overloads and identical procedure names across objects. A call
//! on a variable whose declared type names an indexed object (`Crypto:
//! Codeunit "Rijndael Cryptography"; Crypto.SetEncryptionData(...)`) is judged
//! against that object's overloads, including extension methods, first by
//! argument count and then by the types of the arguments whose types
//! are known. Any other call is reported only when every indexed
//! workspace/package definition with its name is obsolete; ambiguous names
//! with an active candidate are left to the exact Microsoft semantic bridge.

use al_syntax::IdentifierText;
use std::collections::HashMap;
use std::path::PathBuf;

use al_workspace::Workspace;

use super::Range;

pub const OBSOLETE_USAGE: &str = "AL-NL008";

#[derive(Debug, Clone, serde::Serialize)]
pub struct ObsoleteUsageFinding {
    pub file: PathBuf,
    pub range: Range,
    pub message: String,
}

#[derive(Default, Clone, PartialEq)]
pub(crate) struct DefinitionSummary {
    total: usize,
    obsolete: usize,
    reason: Option<String>,
    tag: Option<String>,
}

pub fn obsolete_usages(
    workspace: &Workspace,
) -> Result<Vec<ObsoleteUsageFinding>, super::WorkspaceQueryError> {
    obsolete_usages_in(workspace, None)
}

/// [`obsolete_usages`] whose call sites come only from `only`, when given.
/// The definitions still come from every source and package, so a finding in
/// `only` is the same as in the whole-project run.
pub fn obsolete_usages_in(
    workspace: &Workspace,
    only: Option<&std::path::Path>,
) -> Result<Vec<ObsoleteUsageFinding>, super::WorkspaceQueryError> {
    let mut facts = super::native_facts::facts(workspace);
    if let Some(error) = facts.error.take() {
        return Err(error.into());
    }
    let key = (facts.obsolete_version, facts.package_generation);
    let names = super::native_facts::memo(workspace, "obsolete names", key, true, || {
        obsolete_names(workspace, &facts)
    });
    if names.1.is_empty() {
        return Ok(Vec::new());
    }
    // Neither shared version changes when only a namespace changes. Read
    // headers once per snapshot and keep the method index across body edits.
    let owners = super::native_facts::memo(
        workspace,
        "obsolete method owners",
        super::pass_rows::Same(facts.files.clone()),
        true,
        || method_owners(&facts),
    );
    let workspace_methods = super::native_facts::memo(
        workspace,
        "workspace methods",
        (
            facts.obsolete_version,
            super::pass_rows::Equal(owners.clone()),
        ),
        true,
        || workspace_methods(&facts, owners.clone()),
    );

    let files: Vec<al_workspace::IndexedFile> = facts
        .files
        .iter()
        .filter(|(path, file)| file.objects.is_some() && only.is_none_or(|only| *path == only))
        .map(|(path, file)| al_workspace::IndexedFile {
            path: path.clone(),
            entry: std::sync::Arc::clone(file.entry()),
            objects: Vec::new(),
        })
        .collect();
    let scan = |file: &al_workspace::IndexedFile| {
        super::pass_rows::note(workspace, super::pass_rows::Work::Obsolete, 1);
        Ok::<_, std::convert::Infallible>(file_usages(workspace, &names, &workspace_methods, file))
    };
    // A file's findings read its text and tree, which the per file key
    // holds, and the names, the workspace methods and the package entries of
    // the symbol index, which the inputs key holds. The names and methods
    // compare by value, so an edit that ends with the declarations it began
    // with keeps the findings of the other files.
    let found = match only {
        Some(_) => files
            .iter()
            .map(|file| scan(file).map(std::sync::Arc::new))
            .collect(),
        None => super::pass_rows::per_file(
            &super::diagnostics::native_pass_cache(workspace).obsolete,
            ObsoleteInputs(
                super::pass_rows::Equal(std::sync::Arc::clone(&names)),
                super::pass_rows::Equal(std::sync::Arc::clone(&workspace_methods)),
                facts.package_generation,
            ),
            &files,
            scan,
        ),
    };
    let found: Vec<_> = found.unwrap_or_else(|never| match never {});
    let mut findings: Vec<ObsoleteUsageFinding> =
        found.iter().flat_map(|file| file.iter().cloned()).collect();
    findings.sort_by(|a, b| {
        a.file
            .cmp(&b.file)
            .then(a.range.start.line.cmp(&b.range.start.line))
            .then(a.range.start.character.cmp(&b.range.start.character))
    });
    Ok(findings)
}

/// What the obsolete call findings of a file read besides the file: the
/// names, the workspace methods, and the package generation of the symbol
/// index whose package entries `bound_call` reads.
#[derive(PartialEq)]
pub(crate) struct ObsoleteInputs(
    super::pass_rows::Equal<ObsoleteNames>,
    super::pass_rows::Equal<WorkspaceMethods>,
    u64,
);

/// The calls to obsolete procedures in `file`, in the order they appear.
fn file_usages(
    workspace: &Workspace,
    names: &ObsoleteNames,
    workspace_methods: &WorkspaceMethods,
    file: &al_workspace::IndexedFile,
) -> Vec<ObsoleteUsageFinding> {
    let (unambiguously_obsolete, partly_obsolete) = (&names.0, &names.1);
    let (text, tree) = (file.entry.0.as_str(), &file.entry.1);
    let resolver = al_syntax::TypeResolver::new(tree, text);
    let mut findings = Vec::new();
    for (name, range) in al_syntax::collect_call_sites(tree, text) {
        if !partly_obsolete.contains(&name) {
            continue;
        }
        let bound = bound_call(
            workspace,
            workspace_methods,
            &resolver,
            tree,
            text,
            &range,
            &name,
        );
        let summary = match &bound {
            Some(Binding::Obsolete(summary)) => summary,
            Some(Binding::Active) => continue,
            None => match unambiguously_obsolete.get(&name) {
                Some(summary) => summary,
                None => continue,
            },
        };
        let mut detail = String::new();
        if let Some(reason) = summary.reason.as_deref().filter(|value| !value.is_empty()) {
            // Microsoft's reasons usually end in a full stop already.
            detail.push_str(&format!(" Reason: {}.", reason.trim_end_matches('.')));
        }
        if let Some(tag) = summary.tag.as_deref().filter(|value| !value.is_empty()) {
            detail.push_str(&format!(" Obsolete tag: {tag}."));
        }
        findings.push(ObsoleteUsageFinding {
            file: file.path.clone(),
            range: al_syntax::ts_range_to_syntax(&range, text.as_bytes()).into(),
            message: format!(
                "Call to obsolete procedure `{}`.{}",
                &text[range.start_byte..range.end_byte],
                detail
            ),
        });
    }
    findings
}

/// The names whose every definition is obsolete, with what the definitions
/// say, and the names with at least one obsolete definition. Definitions come
/// from every source file, also one with a syntax error, and from the package
/// entries of the symbol index. Its `workspace` entries are left out: only a
/// call graph build rewrites them, so after an edit they kept a removed
/// `[Obsolete]` and the old procedure names.
pub(crate) type ObsoleteNames = (
    HashMap<String, DefinitionSummary>,
    std::collections::HashSet<String>,
);

// The name-only rule needs the active package declarations too. A local
// [Obsolete] procedure may share its name with one of them after an edit.
// One active declaration is enough to suppress the fallback. Keep full
// summaries only for the much smaller set of obsolete declarations.
#[derive(Default)]
struct PackageMethods {
    active: std::collections::HashSet<String>,
    obsolete: HashMap<String, DefinitionSummary>,
}

fn package_methods(workspace: &Workspace) -> std::sync::Arc<PackageMethods> {
    super::native_facts::memo(
        workspace,
        "package methods",
        workspace.symbols.package_generation(),
        true,
        || {
            let mut methods = PackageMethods::default();
            for object in workspace.symbols.all_entries() {
                if al_symbols::source_availability::is_workspace_package(&object.package) {
                    continue;
                }
                for method in &object.methods {
                    let name = method.name.identifier_key();
                    let Some(attribute) = method
                        .attributes
                        .iter()
                        .find(|attr| attr.name.eq_ignore_ascii_case("Obsolete"))
                    else {
                        methods.active.insert(name);
                        continue;
                    };
                    let summary = methods.obsolete.entry(name).or_default();
                    summary.total += 1;
                    summary.obsolete += 1;
                    let argument = |index: usize| {
                        attribute
                            .arguments
                            .get(index)
                            .map(|value| value.trim_matches(['\'', '"']).to_string())
                    };
                    summary.reason = summary.reason.take().or_else(|| argument(0));
                    summary.tag = summary.tag.take().or_else(|| argument(1));
                }
            }
            methods
        },
    )
}

fn obsolete_names(workspace: &Workspace, facts: &super::native_facts::Facts) -> ObsoleteNames {
    let mut definitions: HashMap<String, DefinitionSummary> = HashMap::new();
    for file in facts.files.values() {
        for name in &file.procedure_names {
            definitions.entry(name.clone()).or_default().total += 1;
        }
    }
    for file in facts.files.values() {
        for (name, reason, tag) in &file.obsolete_procedures {
            let summary = definitions.entry(name.clone()).or_default();
            summary.obsolete += 1;
            summary.reason = summary.reason.take().or_else(|| reason.clone());
            summary.tag = summary.tag.take().or_else(|| tag.clone());
        }
    }

    let packages = package_methods(workspace);
    for (name, package) in &packages.obsolete {
        let summary = definitions.entry(name.clone()).or_default();
        summary.total += package.total;
        summary.obsolete += package.obsolete;
        summary.reason = summary.reason.take().or_else(|| package.reason.clone());
        summary.tag = summary.tag.take().or_else(|| package.tag.clone());
    }

    // Bound calls can still select an obsolete overload of an active name.
    let mut unambiguous = HashMap::new();
    let mut candidates = std::collections::HashSet::new();
    for (name, summary) in definitions {
        if summary.obsolete > 0 {
            if summary.total == summary.obsolete && !packages.active.contains(&name) {
                unambiguous.insert(name.clone(), summary);
            }
            candidates.insert(name);
        }
    }
    (unambiguous, candidates)
}

/// The lowercase names of the procedures and events one file declares.
pub(crate) fn declared_procedure_names(tree: &tree_sitter::Tree, text: &str) -> Vec<String> {
    al_syntax::extract_document_symbols(tree, text)
        .into_iter()
        .flat_map(|symbol| symbol.children.into_iter().flatten())
        .filter(|child| {
            matches!(
                child.kind,
                al_syntax::types::SyntaxSymbolKind::Function
                    | al_syntax::types::SyntaxSymbolKind::Event
            )
        })
        .map(|procedure| procedure.name.unquote_identifier().identifier_key())
        .collect()
}

/// What a call bound to its receiver's object resolves to.
enum Binding {
    /// Every overload the call can mean is obsolete.
    Obsolete(DefinitionSummary),
    /// At least one overload the call can mean is not.
    Active,
}

type Owner = (al_symbols::ObjectKind, String, String);
type Owners = Vec<Option<Owner>>;

// Aligned with FileFacts::object_methods in path and declaration order.
// ObjectRecord.extends contains only the final identifier, so consult
// the original header to distinguish A.Twin from B.Twin.
fn method_owners(facts: &super::native_facts::Facts) -> Owners {
    let mut owners = Vec::new();
    let mut bases: HashMap<_, Vec<String>> = HashMap::new();
    let mut short_targets = Vec::new();
    for file in facts.files.values() {
        let root = file.tree().root_node();
        let source = file.text().as_bytes();
        let mut cursor = root.walk();
        let namespace = root
            .named_children(&mut cursor)
            .find(|node| {
                node.kind() == "namespace_or_using_declaration"
                    && node
                        .child_by_field_name("keyword")
                        .and_then(|n| n.utf8_text(source).ok())
                        .is_some_and(|word| word.eq_ignore_ascii_case("namespace"))
            })
            .and_then(|node| node.child_by_field_name("name")?.utf8_text(source).ok())
            .unwrap_or_default()
            .identifier_key();
        for (kind, name, _) in &file.object_methods {
            let owner = if let Some(base) = kind.base_kind() {
                file.objects
                    .as_ref()
                    .and_then(|objects| {
                        objects
                            .iter()
                            .find(|obj| obj.kind == *kind && obj.info.name.is_identifier(name))
                    })
                    .and_then(|obj| al_syntax::extension_target(obj.node(file.tree()), source))
                    .map(|target| {
                        if target.namespace.is_empty() {
                            short_targets.push((owners.len(), namespace.clone()));
                        }
                        (
                            base,
                            al_syntax::clean_identifier(target.name).identifier_key(),
                            target.namespace.identifier_key(),
                        )
                    })
            } else {
                bases
                    .entry((*kind, name.clone()))
                    .or_default()
                    .push(namespace.clone());
                Some((*kind, name.clone(), namespace.clone()))
            };
            owners.push(owner);
        }
    }
    // A short target can still extend a qualified receiver. Prefer a
    // declaration in the extension's namespace, then a unique base.
    for (index, current) in short_targets {
        if let Some((kind, name, namespace)) = &mut owners[index] {
            if let Some(available) = bases.get(&(*kind, name.clone())) {
                if available.contains(&current) {
                    *namespace = current;
                } else if let [only] = available.as_slice() {
                    namespace.clone_from(only);
                }
            }
        }
    }
    owners
}

type MethodsByNamespace = HashMap<String, Vec<al_symbols::MethodSymbol>>;

pub(crate) struct WorkspaceMethods {
    by_object: HashMap<(al_symbols::ObjectKind, String), MethodsByNamespace>,
    files: Vec<(PathBuf, String)>,
    owners: std::sync::Arc<Owners>,
}

impl PartialEq for WorkspaceMethods {
    fn eq(&self, other: &Self) -> bool {
        self.files == other.files && self.owners == other.owners
    }
}

fn workspace_methods(
    facts: &super::native_facts::Facts,
    owners: std::sync::Arc<Owners>,
) -> WorkspaceMethods {
    let mut by_object: HashMap<_, MethodsByNamespace> = HashMap::new();
    let mut files = Vec::new();
    let mut headers = owners.iter();
    for (path, file) in facts.files.iter() {
        if !file.object_methods.is_empty() {
            files.push((path.clone(), file.methods_json().to_string()));
        }
        for (kind, _, methods) in &file.object_methods {
            let Some(Some((base, name, namespace))) = headers.next() else {
                continue;
            };
            by_object
                .entry((*base, name.clone()))
                .or_default()
                .entry(namespace.clone())
                .or_default()
                .extend(
                    methods
                        .iter()
                        .filter(|method| kind == base || !method.is_local)
                        .cloned(),
                );
        }
    }
    WorkspaceMethods {
        by_object,
        files,
        owners,
    }
}

// Section heads such as field(Result; Rec.Extra()) have flat tokens
// instead of a member_call_suffix. Stay within this one expression.
fn previous_token(node: tree_sitter::Node<'_>) -> Option<tree_sitter::Node<'_>> {
    std::iter::successors(node.prev_sibling(), |n| n.prev_sibling()).find(|n| !n.is_extra())
}

/// Binds a call on a typed receiver to the overloads of the receiver's
/// object: a package object's from the symbol index, a workspace object's
/// from the current facts. The index's own `workspace` entries change only
/// on a call graph build, so after an edit they kept a removed `[Obsolete]`.
/// Only fall back to the global name when we cannot identify the receiver.
fn bound_call(
    workspace: &Workspace,
    workspace_methods: &WorkspaceMethods,
    resolver: &al_syntax::TypeResolver<'_>,
    tree: &tree_sitter::Tree,
    text: &str,
    range: &tree_sitter::Range,
    name: &str,
) -> Option<Binding> {
    let source = text.as_bytes();
    let member = tree
        .root_node()
        .descendant_for_byte_range(range.start_byte, range.end_byte)?;
    let callee = al_syntax::binding::outermost_name(member);
    let suffix = callee.parent()?;
    let receiver = match suffix.kind() {
        "member_call_suffix" if suffix.child_by_field_name("member") == Some(callee) => {
            let receiver = previous_token(suffix)?;
            if receiver.kind() != "primary_expression" || receiver.named_child_count() != 1 {
                return None;
            }
            receiver
        }
        "parenthesized_block" | "bracketed_block" => {
            let dot = previous_token(callee)?;
            let receiver = previous_token(dot)?;
            if dot.utf8_text(source).ok()? != "."
                || !al_syntax::binding::is_identifier_occurrence(receiver)
                || previous_token(receiver)
                    .is_some_and(|node| matches!(node.utf8_text(source), Ok("." | "::")))
            {
                return None;
            }
            receiver
        }
        _ => return None,
    };
    let receiver_name = receiver.utf8_text(source).ok()?.unquote_identifier();
    let position = al_syntax::ts_range_to_syntax(&receiver.range(), source).start;
    let declared = resolver.resolve_type(&receiver_name, position)?;
    let Some(object_kind) = object_kind_of(declared.type_keyword()) else {
        // A built-in type's methods cannot bind to an AL object procedure.
        return Some(Binding::Active);
    };
    let subtype = declared.type_subtype.as_deref()?;
    let qualified = declared.subtype_is_qualified
        || (matches!(declared.scope, al_syntax::VariableScope::TriggerImplicit)
            && (receiver_name.is_identifier("Rec") || receiver_name.is_identifier("xRec"))
            && !workspace_methods
                .by_object
                .contains_key(&(object_kind, subtype.identifier_key())));
    let split = qualified
        .then(|| crate::resolution::type_text::split_last(subtype, "."))
        .flatten();
    let namespace = split.map(|(ns, _)| ns.trim());
    let short = split.map(|(_, name)| name.unquote_identifier());
    let object_name = short.as_deref().unwrap_or(subtype);
    let matches_namespace = |ns: &str| namespace.is_none_or(|expected| expected.is_identifier(ns));

    let arguments: Vec<Option<String>> = if suffix.kind() == "member_call_suffix" {
        suffix
            .child_by_field_name("call")
            .and_then(|call| call.named_child(0))
            .map(|list| {
                let mut cursor = list.walk();
                list.named_children(&mut cursor)
                    .filter(|child| child.kind() == "expression")
                    .map(|argument| argument_type(resolver, argument, source))
                    .collect()
            })
            .unwrap_or_default()
    } else {
        // Nested blocks are single tokens. Only top-level commas separate
        // arguments, and a flat argument need not be a single literal.
        let block = al_syntax::binding::next_non_comment(callee)?;
        let mut cursor = block.walk();
        let tokens: Vec<_> = block
            .named_children(&mut cursor)
            .filter(|n| !n.is_extra())
            .collect();
        if tokens.is_empty() {
            Vec::new()
        } else {
            tokens
                .split(|token| token.kind() == "comma")
                .map(|arg| match arg {
                    [token] => argument_type(resolver, *token, source),
                    _ => None,
                })
                .collect()
        }
    };

    let package_objects: Vec<_> = workspace
        .symbols
        .get_by_name(object_name)
        .into_iter()
        .filter(|entry| {
            entry.kind == object_kind
                && !al_symbols::source_availability::is_workspace_package(&entry.package)
        })
        .collect();
    let mut extensions = workspace.symbols.get_extensions_of(object_name);
    let mut rejected_target = false;
    if let Some(expected) = namespace {
        extensions.retain(|entry| {
            entry.kind.base_kind() == Some(object_kind)
                && !al_symbols::source_availability::is_workspace_package(&entry.package)
                && entry
                    .methods
                    .iter()
                    .any(|method| !method.is_local && method.name.is_identifier(name))
        });
        let candidates = extensions.len();
        // A dependency cannot extend a workspace table. For a short target
        // use its package bases, never the extension's own namespace. The
        // symbol index's composition also checks an explicit target app id.
        extensions.retain(|extension| {
            let mut found = false;
            for base in &package_objects {
                if extension.extends_app_id.is_some()
                    && !al_symbols::composition::get_composed_for_base(
                        &workspace.symbols,
                        base.clone(),
                    )
                    .is_some_and(|object| {
                        object
                            .extensions
                            .iter()
                            .any(|candidate| std::sync::Arc::ptr_eq(candidate, extension))
                    })
                {
                    continue;
                }
                if !base.namespace.is_identifier(expected) {
                    return false;
                }
                found = true;
            }
            found
        });
        rejected_target = candidates != extensions.len();
        extensions.extend(workspace.symbols.get_extensions_of(subtype));
    }
    let local = workspace_methods
        .by_object
        .get(&(object_kind, object_name.identifier_key()));
    let overloads: Vec<_> = package_objects
        .iter()
        .filter(|entry| matches_namespace(&entry.namespace))
        .flat_map(|entry| &entry.methods)
        .chain(
            extensions
                .iter()
                .filter(|entry| {
                    entry.kind.base_kind() == Some(object_kind)
                        && !al_symbols::source_availability::is_workspace_package(&entry.package)
                })
                .flat_map(|entry| &entry.methods)
                .filter(|method| !method.is_local),
        )
        .chain(
            local
                .into_iter()
                .flatten()
                .filter(|(ns, _)| matches_namespace(ns))
                .flat_map(|(_, methods)| methods),
        )
        .filter(|method| method.name.is_identifier(name))
        .collect();
    if overloads.is_empty() {
        // A known receiver's missing member (e.g. Record.Reset) cannot
        // refer to a procedure on an unrelated object. Keep the name-only
        // fallback for missing dependencies.
        return (local.is_some()
            || !package_objects.is_empty()
            || rejected_target
            || (object_kind == al_symbols::ObjectKind::Table
                && al_syntax::language_data::is_record_method(name)))
        .then_some(Binding::Active);
    }
    let same_arity: Vec<_> = overloads
        .iter()
        .copied()
        .filter(|method| method.parameters.len() == arguments.len())
        .collect();
    let exact: Vec<_> = same_arity
        .iter()
        .copied()
        .filter(|method| {
            method
                .parameters
                .iter()
                .zip(&arguments)
                .all(|(parameter, argument)| {
                    argument
                        .as_deref()
                        .is_none_or(|argument| base_type(&parameter.type_name) == argument)
                })
        })
        .collect();
    let candidates = if !exact.is_empty() {
        exact
    } else if !same_arity.is_empty() {
        same_arity
    } else {
        overloads
    };
    let mut summary = DefinitionSummary::default();
    for method in candidates {
        summary.total += 1;
        if let Some(attribute) = method
            .attributes
            .iter()
            .find(|attribute| attribute.name.eq_ignore_ascii_case("Obsolete"))
        {
            summary.obsolete += 1;
            summary.reason = summary.reason.take().or_else(|| {
                attribute
                    .arguments
                    .first()
                    .map(|value| value.trim_matches(['\'', '"']).to_string())
            });
            summary.tag = summary.tag.take().or_else(|| {
                attribute
                    .arguments
                    .get(1)
                    .map(|value| value.trim_matches(['\'', '"']).to_string())
            });
        }
    }
    Some(if summary.obsolete == summary.total {
        Binding::Obsolete(summary)
    } else {
        Binding::Active
    })
}

/// The object kind a variable of `type_name` refers to.
fn object_kind_of(type_name: &str) -> Option<al_symbols::ObjectKind> {
    if type_name.eq_ignore_ascii_case("record") {
        return Some(al_symbols::ObjectKind::Table);
    }
    type_name
        .parse::<al_symbols::ObjectKind>()
        .ok()
        .filter(|kind| !kind.is_extension())
}

/// A type name without its length and subtype, lower-cased: `Text[100]` and
/// `text` are both `text`.
fn base_type(type_name: &str) -> String {
    type_name
        .split(|c: char| c == '[' || c.is_whitespace())
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// The type of a call argument when it is evident: a string literal is
/// `text`, an integer literal `integer`, a variable its declared type.
fn argument_type(
    resolver: &al_syntax::TypeResolver<'_>,
    argument: tree_sitter::Node<'_>,
    source: &[u8],
) -> Option<String> {
    let mut node = argument;
    while node.named_child_count() == 1 && node.kind() != "name" {
        node = node.named_child(0)?;
    }
    match node.kind() {
        "string" | "verbatim_string" => Some("text".to_string()),
        "integer" => Some("integer".to_string()),
        "decimal" => Some("decimal".to_string()),
        "name" => {
            let name = node.utf8_text(source).ok()?.unquote_identifier();
            let position = al_syntax::ts_range_to_syntax(&node.range(), source).start;
            resolver
                .resolve_type(&name, position)
                .map(|declared| base_type(&declared.type_name))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use al_symbols::{AttributeSymbol, MethodSymbol, ObjectKind, SymbolEntry};

    #[test]
    fn flags_call_when_every_known_definition_is_obsolete() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            PathBuf::from("/proj/Legacy.al"),
            r#"codeunit 50100 Legacy
{
    [Obsolete('Use NewMethod', '25.0')]
    procedure OldMethod()
    begin
    end;
}"#
            .to_string(),
        );
        workspace.file_index.add_file(
            PathBuf::from("/proj/Caller.al"),
            r#"codeunit 50101 Caller
{
    trigger OnRun()
    begin
        OldMethod();
    end;
}"#
            .to_string(),
        );

        let findings = obsolete_usages(&workspace).unwrap();
        let finding = findings
            .iter()
            .find(|finding| finding.file.ends_with("Caller.al"))
            .expect("obsolete call should be diagnosed");
        assert!(finding.message.contains("Use NewMethod"));
        assert!(finding.message.contains("25.0"));
    }

    #[test]
    fn active_overload_suppresses_name_only_finding() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            PathBuf::from("/proj/Legacy.al"),
            r#"codeunit 50100 Legacy
{
    [Obsolete('Use another method', '25.0')]
    procedure SharedName()
    begin
    end;
}"#
            .to_string(),
        );
        workspace.file_index.add_file(
            PathBuf::from("/proj/Active.al"),
            r#"codeunit 50101 Active
{
    procedure SharedName(Value: Integer)
    begin
    end;

    trigger OnRun()
    begin
        SharedName(1);
    end;
}"#
            .to_string(),
        );

        assert!(
            obsolete_usages(&workspace).unwrap().is_empty(),
            "an active same-name definition requires exact binding, so native lint must stay quiet"
        );
    }

    fn method(name: &str, parameter_types: &[&str], obsolete: bool) -> MethodSymbol {
        MethodSymbol {
            name: name.to_string(),
            parameters: parameter_types
                .iter()
                .enumerate()
                .map(|(index, type_name)| al_symbols::ParameterSymbol {
                    name: format!("P{index}"),
                    type_name: (*type_name).to_string(),
                    is_var: false,
                })
                .collect(),
            return_type: None,
            attributes: if obsolete {
                vec![AttributeSymbol {
                    name: "Obsolete".to_string(),
                    arguments: vec!["'Use SecretText'".to_string(), "'24.0'".to_string()],
                }]
            } else {
                Vec::new()
            },
            is_local: false,
            is_internal: false,
            is_protected: false,
        }
    }

    /// Rijndael Cryptography.SetEncryptionData has a Text overload, obsolete,
    /// and a SecretText one. The name-only rule saw an active definition and
    /// never reported either call.
    #[test]
    fn a_call_is_judged_against_the_overload_its_arguments_select() {
        let workspace = Workspace::new();
        workspace.symbols.add_entries_owned(vec![SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 1258,
            name: "Rijndael Cryptography".to_string(),
            package: "System Application".to_string(),
            methods: vec![
                method("SetEncryptionData", &["Text", "Text"], true),
                method("SetEncryptionData", &["SecretText", "Text"], false),
            ],
            ..SymbolEntry::default()
        }]);
        workspace.file_index.add_file(
            PathBuf::from("/proj/Caller.al"),
            r#"codeunit 50101 Caller
{
    procedure Old(KeyText: Text)
    var
        Crypto: Codeunit "Rijndael Cryptography";
    begin
        Crypto.SetEncryptionData(KeyText, 'iv');
    end;

    procedure New(KeySecret: SecretText)
    var
        Crypto: Codeunit "Rijndael Cryptography";
    begin
        Crypto.SetEncryptionData(KeySecret, 'iv');
    end;
}"#
            .to_string(),
        );

        let findings = obsolete_usages(&workspace).unwrap();

        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(findings[0].range.start.line, 6, "{findings:#?}");
        assert!(findings[0].message.contains("Use SecretText"));
    }

    /// A call on an object whose own method is active is not reported, even
    /// when every other object's method of that name is obsolete.
    #[test]
    fn a_call_on_an_object_with_an_active_method_is_not_reported() {
        let workspace = Workspace::new();
        workspace.symbols.add_entries_owned(vec![
            SymbolEntry {
                kind: ObjectKind::Codeunit,
                id: 1,
                name: "Old API".to_string(),
                package: "Base".to_string(),
                methods: vec![method("Run2", &[], true)],
                ..SymbolEntry::default()
            },
            SymbolEntry {
                kind: ObjectKind::Codeunit,
                id: 2,
                name: "New API".to_string(),
                package: "Base".to_string(),
                methods: vec![method("Run2", &[], false)],
                ..SymbolEntry::default()
            },
        ]);
        workspace.file_index.add_file(
            PathBuf::from("/proj/Caller.al"),
            r#"codeunit 50101 Caller
{
    trigger OnRun()
    var
        Api: Codeunit "New API";
        Legacy: Codeunit "Old API";
    begin
        Api.Run2();
        Legacy.Run2();
    end;
}"#
            .to_string(),
        );

        let findings = obsolete_usages(&workspace).unwrap();

        assert_eq!(findings.len(), 1, "{findings:#?}");
        assert_eq!(findings[0].range.start.line, 8, "{findings:#?}");
    }

    #[test]
    fn editing_a_procedure_reuses_package_counts_but_a_package_change_replaces_them() {
        let workspace = Workspace::new();
        let package = |name: &str, obsolete: bool| SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: if obsolete { 1 } else { 2 },
            name: name.to_owned(),
            package: "Base".to_owned(),
            methods: vec![method("Legacy", &[], obsolete)],
            ..SymbolEntry::default()
        };
        workspace
            .symbols
            .add_entries_owned(vec![package("First", true)]);
        let initial = package_methods(&workspace);
        let edit = |declaration: &str| {
            workspace.file_index.add_file(
                PathBuf::from("/proj/Caller.al"),
                format!("codeunit 50100 Caller {{ trigger OnRun() begin Legacy(); end; {declaration} }}"),
            );
            obsolete_usages(&workspace).unwrap()
        };
        assert_eq!(edit("").len(), 1);
        assert!(edit("procedure Legacy() begin end;").is_empty());
        let obsolete = "[Obsolete('Use New', '26.0')] procedure Legacy() begin end;";
        let both = edit(obsolete);
        assert_eq!(both.len(), 1);
        assert!(both[0].message.contains("Use New"), "{both:?}");
        assert!(std::sync::Arc::ptr_eq(
            &initial,
            &package_methods(&workspace)
        ));
        workspace
            .symbols
            .add_entries_owned(vec![package("Another", false)]);
        assert!(obsolete_usages(&workspace).unwrap().is_empty());
        assert!(!std::sync::Arc::ptr_eq(
            &initial,
            &package_methods(&workspace)
        ));
    }

    #[test]
    fn an_active_package_definition_suppresses_a_workspace_only_obsolete_name() {
        let workspace = Workspace::new();
        workspace.symbols.add_entries_owned(vec![SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 1,
            name: "Active API".to_owned(),
            package: "Base".to_owned(),
            methods: vec![method("OldMethod", &[], false)],
            ..SymbolEntry::default()
        }]);
        workspace.file_index.add_file(
            PathBuf::from("/proj/Caller.al"),
            "codeunit 50100 Caller { trigger OnRun() begin OldMethod(); end; [Obsolete('Use New', '26.0')] procedure OldMethod() begin end; }".into(),
        );
        assert!(obsolete_usages(&workspace).unwrap().is_empty());
    }

    #[test]
    fn pending_table_and_its_extension_bind_by_receiver_even_after_retargeting() {
        let workspace = Workspace::new();
        let caller = PathBuf::from("/proj/Caller.al");
        workspace.file_index.add_file(
            caller.clone(),
            r#"table 50100 Twin
{
    ObsoleteState = Pending;
    fields { field(1; Id; Integer) {} }
    procedure CheckRec()
    begin
        Rec.Extra();
    end;
}
table 50101 Other { fields { field(1; Id; Integer) {} } }
codeunit 50102 Twin
{
    procedure Extra() begin end;
    [Obsolete('Codeunit only', '25.0')]
    procedure Reset() begin end;
    procedure CheckRecord(Item: Record Twin)
    begin
        Item /* a */ . /* b */ Extra();
        Item.Reset();
        // Item.Extra();
        Message('Item.Extra()');
    end;
    procedure CheckObject(Item: Codeunit Twin)
    begin
        Item.Extra();
        Item.Reset();
    end;
}"#
            .into(),
        );
        let retarget = |target: &str| {
            workspace.file_index.add_file(PathBuf::from("/proj/More.al"), format!(
                "tableextension 50103 More extends {target} {{ [Obsolete('Extension', '26.0')] procedure Extra() begin end; }}"
            ));
            let findings = obsolete_usages(&workspace).unwrap();
            findings
                .into_iter()
                .map(|finding| {
                    assert_eq!(finding.file, caller);
                    let range = finding.range;
                    assert_eq!(range.start.line, range.end.line);
                    assert_eq!(range.end.character, range.start.character + 5);
                    (range.start.line, range.start.character, finding.message)
                })
                .collect::<Vec<_>>()
        };
        let extra = "Call to obsolete procedure `Extra`. Reason: Extension. Obsolete tag: 26.0.";
        let reset =
            "Call to obsolete procedure `Reset`. Reason: Codeunit only. Obsolete tag: 25.0.";
        assert_eq!(
            retarget("Twin"),
            vec![
                (6, 12, extra.to_owned()),
                (17, 31, extra.to_owned()),
                (25, 13, reset.to_owned())
            ]
        );
        assert_eq!(retarget("Other"), vec![(25, 13, reset.to_owned())]);
    }

    #[test]
    fn qualified_receivers_follow_namespace_only_edits_to_bases_and_extensions() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            PathBuf::from("/proj/Use.al"),
            r#"codeunit 50100 Caller {
    procedure Test(T: Record A.Twin; U: Record B.Twin)
    begin
        T.Extra();
        U.Extra();
        T.Previous();
        U.Previous();
    end;
}"#
            .into(),
        );
        let set_owners = |old: &str, active: &str, old_target: &str, active_target: &str| {
            for (id, ns, target, attribute) in [
                (50101, old, old_target, "[Obsolete('Old', '26.0')]"),
                (50102, active, active_target, ""),
            ] {
                ws.file_index.add_file(PathBuf::from(format!("/proj/Base{id}.al")), format!(
                    "namespace {ns}; table {id} Twin {{ fields {{ field(1; Id; Integer) {{}} }} {attribute} procedure Extra() begin end; }}"
                ));
                ws.file_index.add_file(PathBuf::from(format!("/proj/Ext{id}.al")), format!(
                    "tableextension {id} More{id} extends {target}.Twin {{ {attribute} procedure Previous() begin end; }}"
                ));
            }
            obsolete_usages(&ws)
                .unwrap()
                .into_iter()
                .map(|finding| {
                    assert!(finding.file.ends_with("Use.al"));
                    let range = finding.range;
                    assert_eq!(range.start.character, 10);
                    assert_eq!(range.start.line, range.end.line);
                    (range.start.line, range.end.character)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(set_owners("A", "B", "A", "B"), [(3, 15), (5, 18)]);
        assert_eq!(set_owners("A", "B", "B", "A"), [(3, 15), (6, 18)]);
        assert_eq!(set_owners("B", "A", "B", "A"), [(4, 15), (6, 18)]);
    }

    #[test]
    fn flat_page_source_calls_bind_to_the_page_record() {
        let ws = Workspace::new();
        ws.file_index.add_file(
            PathBuf::from("/proj/Page.al"),
            r#"table 50100 Example { fields { field(1; Id; Integer) {} } }
tableextension 50101 More extends Example {
    [Obsolete('Page source', '28.0')]
    procedure Legacy(): Integer begin exit(1); end;
}
codeunit 50102 Example { procedure Legacy(): Integer begin exit(2); end; }
page 50103 CardExample {
    SourceTable = Example;
    layout { area(Content) {
        field(Result; Rec.Legacy()) { }
        field(Other; Api.Legacy()) { }
    } }
    var Api: Codeunit Example;
}"#
            .into(),
        );
        let findings = obsolete_usages(&ws).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        let range = &findings[0].range;
        assert_eq!((range.start.line, range.start.character), (9, 26));
        assert_eq!((range.end.line, range.end.character), (9, 32));
        assert_eq!(
            findings[0].message,
            "Call to obsolete procedure `Legacy`. Reason: Page source. Obsolete tag: 28.0."
        );
    }

    #[test]
    fn package_extensions_only_contribute_to_their_own_base_kind() {
        let workspace = Workspace::new();
        let extension = |kind, id, obsolete| SymbolEntry {
            kind,
            id,
            name: format!("More{id}"),
            package: "Demo".into(),
            extends: Some("Twin".into()),
            methods: vec![method("Extra", &[], obsolete)],
            ..SymbolEntry::default()
        };
        workspace.symbols.add_entries_owned(vec![
            extension(ObjectKind::TableExtension, 1, true),
            extension(ObjectKind::PageExtension, 2, false),
        ]);
        let source = "codeunit 50100 Caller { procedure Test(T: Record Twin; P: Page Twin) begin T.Extra(); P.Extra(); end; }";
        workspace
            .file_index
            .add_file(PathBuf::from("/proj/Caller.al"), source.into());
        let findings = obsolete_usages(&workspace).unwrap();
        assert_eq!(findings.len(), 1, "{findings:?}");
        assert_eq!(
            findings[0].range.start.character as usize,
            source.find("Extra").unwrap()
        );
        assert!(findings[0].message.contains("Use SecretText"));
    }

    #[test]
    fn short_package_target_uses_the_base_namespace_not_the_extension_namespace() {
        let workspace = Workspace::new();
        workspace.file_index.add_file(
            PathBuf::from("/proj/A.al"),
            r#"namespace A;
table 50110 Twin {
    fields { field(1; Id; Integer) {} }
    [Obsolete('Workspace', '26.0')]
    procedure Extra() begin end;
    procedure Previous() begin end;
}"#
            .into(),
        );
        workspace.file_index.add_file(
            PathBuf::from("/proj/Use.al"),
            r#"codeunit 50111 Caller {
    procedure Test(T: Record A.Twin; U: Record B.Twin)
    begin
        T.Extra();
        U.Extra();
        T.Previous();
        U.Previous();
    end;
}"#
            .into(),
        );
        workspace.symbols.add_entries_owned(vec![SymbolEntry {
            kind: ObjectKind::TableExtension,
            id: 50201,
            name: "More".into(),
            namespace: "Tools".into(),
            package: "Library".into(),
            extends: Some("Twin".into()),
            methods: vec![method("Extra", &[], false), method("Previous", &[], true)],
            ..SymbolEntry::default()
        }]);
        let calls = || {
            obsolete_usages(&workspace)
                .unwrap()
                .into_iter()
                .map(|finding| {
                    assert!(finding.file.ends_with("Use.al"));
                    let range = finding.range;
                    assert_eq!(range.start.character, 10);
                    assert_eq!(range.end.line, range.start.line);
                    (range.start.line, range.end.character, finding.message)
                })
                .collect::<Vec<_>>()
        };
        let old = (
            3,
            15,
            "Call to obsolete procedure `Extra`. Reason: Workspace. Obsolete tag: 26.0.".to_owned(),
        );
        // No base yet: the short target proves neither A nor B.
        assert_eq!(calls().as_slice(), std::slice::from_ref(&old));
        let base = |id, ns: &str| SymbolEntry {
            kind: ObjectKind::Table,
            id,
            name: "Twin".into(),
            namespace: ns.into(),
            package: "Library".into(),
            ..SymbolEntry::default()
        };
        workspace.symbols.add_entries_owned(vec![base(50200, "B")]);
        let previous =
            "Call to obsolete procedure `Previous`. Reason: Use SecretText. Obsolete tag: 24.0.";
        assert_eq!(calls(), [old.clone(), (6, 18, previous.to_owned())]);
        // Two possible dependency namespaces: do not guess a target.
        workspace.symbols.add_entries_owned(vec![base(50202, "C")]);
        assert_eq!(calls(), [old]);
    }

    #[test]
    fn flags_unambiguous_obsolete_package_method() {
        let workspace = Workspace::new();
        workspace.symbols.add_entries_owned(vec![SymbolEntry {
            kind: ObjectKind::Codeunit,
            id: 1,
            name: "Legacy API".to_string(),
            package: "Base".to_string(),
            methods: vec![MethodSymbol {
                name: "OldApi".to_string(),
                parameters: Vec::new(),
                return_type: None,
                attributes: vec![AttributeSymbol {
                    name: "Obsolete".to_string(),
                    arguments: vec!["'Use NewApi'".to_string(), "'26.0'".to_string()],
                }],
                is_local: false,
                is_internal: false,
                is_protected: false,
            }],
            ..SymbolEntry::default()
        }]);
        workspace.file_index.add_file(
            PathBuf::from("/proj/Caller.al"),
            r#"codeunit 50101 Caller
{
    trigger OnRun()
    var
        Api: Codeunit "Legacy API";
    begin
        Api.OldApi();
    end;
}"#
            .to_string(),
        );

        assert_eq!(obsolete_usages(&workspace).unwrap().len(), 1);
    }
}
