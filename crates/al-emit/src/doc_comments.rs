//! `DocComments.xml`, the documentation comments of a package.
//!
//! Microsoft's compiler writes one `<member>` per documented declaration, named
//! by an id such as `M:Codeunit::Sales#Posting.Run(Record@,Integer):Boolean`.
//! [`DocCommentReader`] reads the comments and the parts of the id from the
//! parse tree. [`doc_comments_xml`] writes the file once the objects of the
//! project and its dependencies are known, because a parameter type in an id
//! carries the namespace of the object it names.

use al_symbols::model::{MethodSymbol, ObjectKind};
use tree_sitter::{Node, Tree};

use crate::manifest::{xml_escape_text, AppManifest};
use crate::symbol_extract::{
    child_of_kind, declared_names, extract_parameters, extract_procedure, field_type_from_block,
    is_change_keyword, paren_parts, text, unquote, EmitObject,
};
use crate::symbol_reference::{
    effective_return_type, lookup_subject, merged_resolver, type_keyword_kind, Resolver,
};
use crate::type_text::{TypeShape, TypeSubject};

/// How deep sections nest inside an object. Deeper ones are left out, because
/// each level is a native call and the source decides the depth.
const MAX_SECTION_DEPTH: usize = 64;

/// One declaration with documentation comments.
#[derive(Debug, Clone)]
pub struct DocMember {
    /// The id up to its signature: `M:Codeunit::Sales#Posting.Run`. Empty for a
    /// declaration Microsoft's compiler writes without an id.
    id: String,
    /// The parameters and return type of a method or event.
    signature: Option<MethodSymbol>,
    /// The comment blocks in source order, with their delimiters.
    comments: Vec<String>,
}

/// Where a section stands, which decides the id prefix of its members.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Area {
    Object,
    Controls,
    Actions,
    Labels,
    Query,
    /// Report and XMLport elements, which have an empty id.
    Unnamed,
}

/// Reads the documentation comments of one file.
pub(crate) struct DocCommentReader<'a> {
    src: &'a [u8],
    /// Every comment, directive and inactive branch, in source order.
    trivia: Vec<Node<'a>>,
    /// `Sales#Tools#`, or empty without a namespace.
    namespace: String,
}

impl<'a> DocCommentReader<'a> {
    pub(crate) fn new(tree: &'a Tree, src: &'a [u8], namespace: &str) -> Self {
        Self {
            src,
            trivia: trivia(tree),
            namespace: namespace_prefix(namespace),
        }
    }

    /// The documented declarations of the object `node`.
    pub(crate) fn members(&self, node: Node, kind: ObjectKind, name: &str) -> Vec<DocMember> {
        if kind == ObjectKind::DotNet {
            return Vec::new();
        }
        let mut extraction = Extraction {
            src: self.src,
            file: self,
            members: Vec::new(),
        };
        let root = format!("{kind}::{}{}", self.namespace, escaped_name(name));
        extraction.add(node, format!("O:{root}"), None);
        if let Some(body) = node.child_by_field_name("body") {
            let area = match kind {
                ObjectKind::Query => Area::Query,
                ObjectKind::Report | ObjectKind::ReportExtension | ObjectKind::XmlPort => {
                    Area::Unnamed
                }
                _ => Area::Object,
            };
            extraction.visit(body, &root, area, 0);
        }
        extraction.members
    }

    /// The documentation comments directly before `start`. Other comments and
    /// directives may stand between them and the declaration. One between two
    /// documentation comments cuts off the first.
    fn comments_before(&self, start: usize) -> Vec<String> {
        let mut blocks: Vec<Vec<&str>> = Vec::new();
        let mut next_start = start;
        let mut after_single_line = false;
        let count = self
            .trivia
            .partition_point(|node| node.start_byte() < start);
        for node in self.trivia[..count].iter().rev() {
            let Some(gap) = self.src.get(node.end_byte()..next_start) else {
                break;
            };
            if !gap.iter().all(u8::is_ascii_whitespace) {
                break;
            }
            next_start = node.start_byte();
            let comment = text(*node, self.src).trim_end_matches(['\r', '\n']);
            if is_single_line(comment) {
                let adjacent = gap.iter().filter(|byte| **byte == b'\n').count() <= 1;
                match blocks.last_mut() {
                    Some(block) if after_single_line && adjacent => block.push(comment),
                    _ => blocks.push(vec![comment]),
                }
                after_single_line = true;
            } else if is_multi_line(comment) {
                blocks.push(vec![comment]);
                after_single_line = false;
            } else if !blocks.is_empty() {
                break;
            }
        }
        blocks
            .into_iter()
            .rev()
            .map(|mut lines| {
                lines.reverse();
                lines.join("\n")
            })
            .collect()
    }
}

struct Extraction<'a> {
    src: &'a [u8],
    file: &'a DocCommentReader<'a>,
    members: Vec<DocMember>,
}

/// Every comment, directive and inactive branch of the file, in source order.
fn trivia(tree: &Tree) -> Vec<Node<'_>> {
    let mut out = Vec::new();
    let mut cursor = tree.walk();
    loop {
        let node = cursor.node();
        let is_trivia = matches!(node.kind(), "comment" | "directive" | "inactive_code");
        if is_trivia {
            out.push(node);
        }
        if !is_trivia && cursor.goto_first_child() {
            continue;
        }
        while !cursor.goto_next_sibling() {
            if !cursor.goto_parent() {
                return out;
            }
        }
    }
}

impl Extraction<'_> {
    fn add(&mut self, declaration: Node, id: String, signature: Option<MethodSymbol>) {
        let comments = self.file.comments_before(declaration.start_byte());
        if !comments.is_empty() {
            self.members.push(DocMember {
                id,
                signature,
                comments,
            });
        }
    }

    /// Add the documented declarations inside `body`, whose members have ids
    /// that start with `path`.
    fn visit(&mut self, body: Node, path: &str, area: Area, depth: usize) {
        if depth > MAX_SECTION_DEPTH {
            return;
        }
        let mut cursor = body.walk();
        let mut children: Vec<Node> = body.children(&mut cursor).collect();
        match area {
            // Microsoft's compiler lists the data items of a query before the
            // columns and filters next to them.
            Area::Query => children.sort_by_key(|child| self.keyword(*child) != "dataitem"),
            // It lists the triggers of a report data item before its columns.
            Area::Unnamed if depth > 1 && self.keyword_of_parent(body) == "dataitem" => {
                children.sort_by_key(|child| child.kind() != "trigger_declaration");
            }
            _ => {}
        }
        for child in children {
            match child.kind() {
                "procedure_declaration" | "event_procedure_declaration" | "trigger_declaration" => {
                    let method = extract_procedure(child, self.src);
                    let id = format!("M:{path}.{}", escaped_name(&method.name));
                    self.add(child, id, Some(method));
                }
                "event_declaration" => {
                    let name = self.field_name(child);
                    let parameters = child
                        .child_by_field_name("parameters")
                        .map(|list| extract_parameters(list, self.src))
                        .unwrap_or_default();
                    let event = MethodSymbol {
                        name,
                        parameters,
                        return_type: None,
                        attributes: Vec::new(),
                        is_local: false,
                        is_internal: false,
                        is_protected: false,
                    };
                    let id = format!("EV:{path}.{}", escaped_name(&event.name));
                    self.add(child, id, Some(event));
                }
                "object_var_section" => self.visit_variables(child, path),
                "key_section" => {
                    if let Some(body) = child.child_by_field_name("body") {
                        self.visit(body, path, area, depth + 1);
                    }
                }
                "key_declaration" => self.add_named(child, "K", path),
                "enum_value_declaration" => self.add_named(child, "E", path),
                "property_assignment" if area == Area::Labels => {
                    self.add(child, String::new(), None);
                }
                "object_section" => self.visit_section(child, path, area, depth),
                _ => {}
            }
        }
    }

    fn visit_section(&mut self, section: Node, path: &str, area: Area, depth: usize) {
        let keyword = self.keyword(section);
        let arguments = child_of_kind(section, "parenthesized_block");
        let body = section.child_by_field_name("body");
        let descend = |extraction: &mut Self, path: &str, area: Area| {
            if let Some(body) = body {
                extraction.visit(body, path, area, depth + 1);
            }
        };
        if is_change_keyword(&keyword) {
            self.add(section, String::new(), None);
            return;
        }
        if keyword == "requestpage" {
            let extends = path.starts_with("ReportExtension::");
            let root = if extends {
                format!(
                    "RequestPageExtension::{}RequestPageExtension",
                    self.file.namespace
                )
            } else {
                format!("RequestPage::{}RequestOptionsPage", self.file.namespace)
            };
            self.add(section, format!("O:{root}"), None);
            descend(self, &root, Area::Object);
            return;
        }
        let Some(arguments) = arguments else {
            match keyword.as_str() {
                "fields" | "keys" | "fieldgroups" | "views" | "dataset" | "elements" | "schema"
                | "rendering" => descend(self, path, area),
                "layout" => descend(self, path, Area::Controls),
                // Microsoft's compiler leaves these out.
                "actions" if path.starts_with("RequestPageExtension::") => {}
                "actions" => descend(self, path, Area::Actions),
                "labels" => descend(self, path, Area::Labels),
                _ => {}
            }
            return;
        };
        let parts = paren_parts(arguments, self.src);
        let part = |index: usize| parts.get(index).map(|part| unquote(part));
        // A table field is written as (number; name; type).
        if area == Area::Object && keyword == "field" {
            let mut path = format!("{path}.{}", escaped_name(&part(1).unwrap_or_default()));
            let declared = field_type_from_block(arguments, self.src);
            if let Some(length) = TypeShape::parse(&declared).length() {
                path.push_str(&format!("[{length}]"));
            }
            self.add(section, format!("F:{path}"), None);
            descend(self, &path, area);
            return;
        }
        let path = format!("{path}.{}", escaped_name(&part(0).unwrap_or_default()));
        let prefix = match (area, keyword.as_str()) {
            (Area::Object, "fieldgroup") => "FG",
            (Area::Object, "view") => "PV",
            (Area::Controls, _) => "C",
            (Area::Actions, _) => "PA",
            (Area::Query, "dataitem") => "QD",
            (Area::Query, "column") => "C",
            (Area::Query, "filter") => "QF",
            _ => "",
        };
        let id = if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}:{path}")
        };
        self.add(section, id, None);
        if keyword != "view" {
            descend(self, &path, area);
        }
    }

    fn visit_variables(&mut self, section: Node, path: &str) {
        let mut cursor = section.walk();
        for variable in section.children(&mut cursor) {
            if variable.kind() != "object_variable_declaration" {
                continue;
            }
            let Some(declaration) = variable.named_child(0) else {
                continue;
            };
            for name in declared_names(declaration, self.src) {
                self.add(variable, format!("V:{path}.{}", escaped_name(&name)), None);
            }
        }
    }

    fn add_named(&mut self, declaration: Node, prefix: &str, path: &str) {
        let name = self.field_name(declaration);
        let id = format!("{prefix}:{path}.{}", escaped_name(&name));
        self.add(declaration, id, None);
    }

    fn field_name(&self, declaration: Node) -> String {
        declaration
            .child_by_field_name("name")
            .map(|name| unquote(text(name, self.src)))
            .unwrap_or_default()
    }

    fn keyword(&self, section: Node) -> String {
        section
            .child_by_field_name("keyword")
            .map(|keyword| text(keyword, self.src).to_ascii_lowercase())
            .unwrap_or_default()
    }

    fn keyword_of_parent(&self, body: Node) -> String {
        body.parent()
            .map(|section| self.keyword(section))
            .unwrap_or_default()
    }
}

fn is_single_line(comment: &str) -> bool {
    comment.starts_with("///") && !comment.starts_with("////")
}

fn is_multi_line(comment: &str) -> bool {
    comment.starts_with("/**") && !comment.starts_with("/***") && comment != "/**/"
}

/// `Sales#Tools#` for the namespace `Sales.Tools`.
fn namespace_prefix(namespace: &str) -> String {
    let namespace = namespace.trim();
    if namespace.is_empty() {
        return String::new();
    }
    format!("{}#", namespace.replace('.', "#"))
}

/// A name as an id spells it: the part after `::`, with the characters that
/// have a meaning in an id replaced.
fn escaped_name(name: &str) -> String {
    let own = name.split_once("::").map_or(name, |(_, own)| own);
    own.replace('.', "#").replace('<', "{").replace('>', "}")
}

/// The type of a parameter or return value as an id spells it.
fn type_id(type_text: &str, resolver: &Resolver) -> String {
    let shape = TypeShape::parse(type_text);
    let reference = lookup_subject(resolver, &shape);
    let mut out = match subject_name(&shape, resolver) {
        Some(name) => {
            let own = escaped_name(&name);
            match type_keyword_kind(shape.keyword()) {
                // A record, a page and the test pages are named without their
                // kind and namespace.
                Some(ObjectKind::Table | ObjectKind::Page) | None => own,
                Some(_) if shape.keyword() == "TestRequestPage" => own,
                Some(kind) => {
                    let namespace = reference.map_or("", |reference| &reference.namespace);
                    format!("{kind}::{}{own}", namespace_prefix(namespace))
                }
            }
        }
        None => shape.name.clone(),
    };
    if !shape.arguments.is_empty() {
        let arguments: Vec<String> = shape
            .arguments
            .iter()
            .map(|argument| {
                subject_name(argument, resolver).unwrap_or_else(|| argument.keyword().to_string())
            })
            .collect();
        out.push_str(&format!(" of [{}]", arguments.join(",")));
    }
    // The last size is missing in Microsoft's ids: `array[2,3]` is `[2,]`.
    if let Some((_, sizes)) = shape.dimensions.split_last() {
        let sizes: String = sizes.iter().map(|size| format!("{size},")).collect();
        out.push_str(&format!("[{sizes}]"));
    }
    out
}

/// The name of the object a type names, as its declaration spells it.
fn subject_name(shape: &TypeShape, resolver: &Resolver) -> Option<String> {
    let declared = lookup_subject(resolver, shape)
        .map(|reference| reference.name.clone())
        .filter(|name| !name.is_empty());
    declared.or_else(|| match shape.subject.as_ref()? {
        TypeSubject::Id(id) => Some(id.to_string()),
        subject => subject.object_name().map(str::to_string),
    })
}

impl DocMember {
    fn full_id(&self, resolver: &Resolver) -> String {
        let mut id = self.id.clone();
        let Some(signature) = &self.signature else {
            return id;
        };
        if !signature.parameters.is_empty() {
            let parameters: Vec<String> = signature
                .parameters
                .iter()
                .map(|parameter| {
                    let reference = if parameter.is_var { "@" } else { "" };
                    format!("{}{reference}", type_id(&parameter.type_name, resolver))
                })
                .collect();
            id.push_str(&format!("({})", parameters.join(",")));
        }
        if let Some(return_type) = effective_return_type(signature) {
            id.push_str(&format!(":{}", type_id(&return_type, resolver)));
        }
        id
    }

    fn write(&self, resolver: &Resolver, out: &mut String) {
        let id = self.full_id(resolver);
        let blocks: Vec<Vec<String>> = self
            .comments
            .iter()
            .map(|comment| comment_lines(comment))
            .collect();
        if !blocks.iter().all(|lines| is_well_formed(&lines.join("\n"))) {
            out.push_str(&format!(
                "        <!-- Badly formed XML comment ignored for member \"{id}\" -->\n"
            ));
            return;
        }
        let name = id.replace('&', "&amp;").replace('"', "&quot;");
        out.push_str(&format!("        <member name=\"{name}\">\n"));
        for line in blocks.iter().flatten() {
            out.push_str(&format!("            {line}\n"));
        }
        out.push_str("        </member>\n");
    }
}

/// The text lines of one comment block, without its delimiters.
fn comment_lines(comment: &str) -> Vec<String> {
    if is_single_line(comment) {
        return single_line_text(comment);
    }
    multi_line_text(comment)
}

/// The text of a block of `///` lines. The space after the slashes goes when
/// every line has one.
fn single_line_text(comment: &str) -> Vec<String> {
    let lines: Vec<&str> = comment
        .lines()
        .map(|line| line.trim_start().strip_prefix("///").unwrap_or_default())
        .collect();
    let spaced = lines
        .iter()
        .all(|line| line.starts_with(char::is_whitespace));
    lines
        .iter()
        .map(|line| {
            let mut characters = line.chars();
            if spaced {
                characters.next();
            }
            characters.as_str().to_string()
        })
        .collect()
}

/// The text of a `/** ... */` block, without a star column that every line has.
fn multi_line_text(comment: &str) -> Vec<String> {
    let mut lines: Vec<&str> = comment.lines().collect();
    let first_is_text = lines.first().is_some_and(|line| line.trim() != "/**");
    let end_has_own_line = lines.len() > 1 && lines.last().is_some_and(|line| line.trim() == "*/");
    if end_has_own_line {
        lines.pop();
    }
    let last = lines.len() - 1;
    let before_end = |index: usize, line: &str| -> String {
        if index == last && !end_has_own_line {
            line.split("*/").next().unwrap_or_default().to_string()
        } else {
            line.to_string()
        }
    };
    let star_column = star_column(&lines[1..]);
    let mut out = Vec::with_capacity(lines.len());
    if first_is_text {
        let line = before_end(0, lines[0].trim_start());
        let text = line.strip_prefix("/**").unwrap_or(&line);
        out.push(
            text.strip_prefix(char::is_whitespace)
                .unwrap_or(text)
                .to_string(),
        );
    }
    for (index, line) in lines.iter().enumerate().skip(1) {
        out.push(before_end(index, &line[star_column..]));
    }
    out
}

/// The length of the `  * ` prefix the lines share, 0 when the first has no star.
fn star_column(lines: &[&str]) -> usize {
    let Some(first) = lines.first() else {
        return 0;
    };
    let indent = first.len() - first.trim_start().len();
    if !first[indent..].starts_with('*') {
        return 0;
    }
    let after_star = &first[indent + 1..];
    let mut prefix = &first[..indent + 1 + after_star.len() - after_star.trim_start().len()];
    for line in &lines[1..] {
        let shared: usize = prefix
            .chars()
            .zip(line.chars())
            .take_while(|(left, right)| left == right)
            .map(|(left, _)| left.len_utf8())
            .sum();
        prefix = &prefix[..shared];
        if prefix.trim().is_empty() {
            return 0;
        }
    }
    prefix.len()
}

/// Whether `text` is well formed XML content as Microsoft's compiler reads a
/// documentation comment. It accepts elements without a namespace prefix,
/// attributes, character and predefined entity references, comments and CDATA,
/// and refuses processing instructions. The XML readers in this workspace
/// accept an unknown entity, `]]>` in text and a duplicate attribute.
fn is_well_formed(text: &str) -> bool {
    check_content(text).is_some()
}

fn check_content(mut rest: &str) -> Option<()> {
    let mut open: Vec<&str> = Vec::new();
    while let Some(first) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("<!--") {
            let (inside, after) = after.split_once("--")?;
            check_characters(inside)?;
            rest = after.strip_prefix('>')?;
        } else if let Some(after) = rest.strip_prefix("<![CDATA[") {
            let (inside, after) = after.split_once("]]>")?;
            check_characters(inside)?;
            rest = after;
        } else if let Some(after) = rest.strip_prefix("</") {
            let (name, after) = xml_name(after)?;
            if open.pop()? != name {
                return None;
            }
            rest = after.trim_start().strip_prefix('>')?;
        } else if let Some(after) = rest.strip_prefix('<') {
            let (name, after) = xml_name(after)?;
            let (is_empty, after) = check_attributes(after)?;
            if !is_empty {
                open.push(name);
            }
            rest = after;
        } else if first == '&' {
            rest = check_reference(rest)?;
        } else {
            if rest.starts_with("]]>") || !is_xml_character(first) {
                return None;
            }
            rest = &rest[first.len_utf8()..];
        }
    }
    open.is_empty().then_some(())
}

/// Read the attributes up to the end of the tag. Returns whether the element is
/// empty (`<a/>`) and the text after it.
fn check_attributes(mut rest: &str) -> Option<(bool, &str)> {
    let mut names: Vec<&str> = Vec::new();
    loop {
        let trimmed = rest.trim_start();
        if let Some(after) = trimmed.strip_prefix("/>") {
            return Some((true, after));
        }
        if let Some(after) = trimmed.strip_prefix('>') {
            return Some((false, after));
        }
        if trimmed.len() == rest.len() {
            return None;
        }
        let (name, after) = xml_name(trimmed)?;
        if names.contains(&name) {
            return None;
        }
        names.push(name);
        let value = after.trim_start().strip_prefix('=')?.trim_start();
        let quote = value.chars().next().filter(|ch| matches!(ch, '"' | '\''))?;
        let mut inside = &value[1..];
        loop {
            let first = inside.chars().next()?;
            if first == quote {
                break;
            }
            if first == '<' || !is_xml_character(first) {
                return None;
            }
            inside = if first == '&' {
                check_reference(inside)?
            } else {
                &inside[first.len_utf8()..]
            };
        }
        rest = &inside[1..];
    }
}

/// Read `&amp;` or `&#65;` and return the text after it.
fn check_reference(text: &str) -> Option<&str> {
    let (entity, after) = text.strip_prefix('&')?.split_once(';')?;
    if matches!(entity, "amp" | "lt" | "gt" | "quot" | "apos") {
        return Some(after);
    }
    let number = entity.strip_prefix('#')?;
    let code = match number.strip_prefix('x') {
        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
        None => number.parse().ok()?,
    };
    char::from_u32(code)
        .filter(|ch| is_xml_character(*ch))
        .map(|_| after)
}

fn xml_name(text: &str) -> Option<(&str, &str)> {
    let first = text.chars().next()?;
    if !first.is_alphabetic() && first != '_' {
        return None;
    }
    let length = text
        .find(|ch: char| !ch.is_alphanumeric() && !matches!(ch, '_' | '-' | '.'))
        .unwrap_or(text.len());
    Some(text.split_at(length))
}

fn check_characters(text: &str) -> Option<()> {
    text.chars().all(is_xml_character).then_some(())
}

fn is_xml_character(ch: char) -> bool {
    matches!(ch, '\t' | '\n' | '\r') || (ch >= ' ' && !matches!(ch, '\u{fffe}' | '\u{ffff}'))
}

/// The `DocComments.xml` part.
pub(crate) fn doc_comments_xml(
    manifest: &AppManifest,
    objects: &[EmitObject],
    external: &Resolver,
) -> String {
    let resolver = merged_resolver(objects, external);
    let mut out = format!(
        "<?xml version=\"1.0\"?>\n<doc>\n    <application>\n        <id>{}</id>\n        \
         <name>{}</name>\n        <publisher>{}</publisher>\n        <version>{}</version>\n    \
         </application>\n    <members>\n",
        xml_escape_text(&manifest.app.id),
        xml_escape_text(&manifest.app.name),
        xml_escape_text(&manifest.app.publisher),
        xml_escape_text(&manifest.app.version),
    );
    for member in objects.iter().flat_map(|object| &object.doc_members) {
        member.write(&resolver, &mut out);
    }
    out.push_str("    </members>\n</doc>\n");
    out
}
