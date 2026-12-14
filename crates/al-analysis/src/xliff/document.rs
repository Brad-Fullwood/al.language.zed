//! Strict reading of an XLIFF 1.2 file that is about to be merged.
//!
//! `parse_xliff` is permissive and returns text only, which suits listing and
//! suggesting. A refresh replaces a translator's file, so this reader refuses
//! every input whose units it cannot identify, and it records the byte range
//! of each element so the refresh can edit the original text in place.

use std::collections::HashMap;
use std::ops::Range;

use quick_xml::events::{BytesStart, Event};
use quick_xml::name::{QName, ResolveResult};
use quick_xml::NsReader;

/// The namespace of every XLIFF 1.2 element.
const XLIFF_NAMESPACE: &str = "urn:oasis:names:tc:xliff:document:1.2";
const XML_NAMESPACE: &str = "http://www.w3.org/XML/1998/namespace";

/// Why a file cannot be refreshed. `code` is stable, `detail` names the unit
/// or line.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {detail}")]
pub struct XliffRejection {
    pub code: &'static str,
    pub detail: String,
}

impl XliffRejection {
    pub(super) fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

/// The namespace of a name, relative to the document it is in, so that names
/// of two files compare equal whatever prefixes the files use.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Space {
    None,
    Xliff,
    Xml,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) struct Attribute {
    pub space: Space,
    pub local: String,
    pub value: String,
}

/// Element content without the spelling differences XML does not give a
/// meaning: entity or literal, `<x/>` or `<x></x>`, attribute order, prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Token {
    Text(String),
    Open {
        space: Space,
        local: String,
        attributes: Vec<Attribute>,
    },
    Close,
}

#[derive(Debug, Clone)]
pub(super) struct Element {
    pub space: Space,
    pub local: String,
    /// The namespace prefix with its colon, or an empty string.
    pub prefix: String,
    pub attributes: Vec<Attribute>,
    /// Where the value of each of `attributes` is, between its quotes.
    value_spans: Vec<Range<usize>>,
    /// The start tag, or the whole element when it is self-closing.
    pub tag: Range<usize>,
    /// The end tag, empty when the element is self-closing.
    pub close: Range<usize>,
    /// The content, filled for the source, target and notes of a unit.
    pub content: Vec<Token>,
}

impl Element {
    pub fn span(&self) -> Range<usize> {
        self.tag.start..self.close.end
    }

    pub fn inner(&self) -> Range<usize> {
        self.tag.end..self.close.start
    }

    pub fn self_closing(&self) -> bool {
        self.close.is_empty()
    }

    pub fn is(&self, local: &str) -> bool {
        self.space == Space::Xliff && self.local == local
    }

    fn attribute_index(&self, local: &str) -> Option<usize> {
        self.attributes
            .iter()
            .position(|attribute| attribute.space == Space::None && attribute.local == local)
    }

    /// The value of an attribute without a prefix.
    pub fn attribute(&self, local: &str) -> Option<&str> {
        self.attribute_index(local)
            .map(|index| self.attributes[index].value.as_str())
    }

    pub fn attribute_value_span(&self, local: &str) -> Option<Range<usize>> {
        self.attribute_index(local)
            .map(|index| self.value_spans[index].clone())
    }

    /// The text of the content without its inline elements.
    pub fn text(&self) -> String {
        self.content
            .iter()
            .filter_map(|token| match token {
                Token::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub(super) struct Unit {
    pub id: String,
    pub element: Element,
    /// The direct children, in document order.
    pub children: Vec<Element>,
}

impl Unit {
    pub fn child(&self, local: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.is(local))
    }

    /// `Document::read` refuses a unit without a source.
    pub fn source(&self) -> &Element {
        self.child("source").expect("a read unit has a source")
    }

    pub fn target(&self) -> Option<&Element> {
        self.child("target")
    }

    /// The notes written by `from`.
    pub fn notes(&self, from: &str) -> Vec<&Element> {
        self.children
            .iter()
            .filter(|child| child.is("note") && child.attribute("from") == Some(from))
            .collect()
    }
}

/// A validated XLIFF 1.2 file with one `<file>` and unique unit ids.
#[derive(Debug)]
pub(super) struct Document<'a> {
    /// The file without its byte order mark. Every range indexes this text.
    pub text: &'a str,
    pub root: Element,
    pub file: Element,
    pub body: Element,
    /// The first group directly in the body.
    pub group: Option<Element>,
    pub units: Vec<Unit>,
    by_id: HashMap<String, usize>,
}

/// The role of an open element.
#[derive(Clone, Copy, PartialEq)]
enum Role {
    Root,
    File,
    Body,
    Group,
    Unit,
    UnitChild,
    Other,
}

impl<'a> Document<'a> {
    pub fn unit(&self, id: &str) -> Option<&Unit> {
        self.by_id.get(id).map(|index| &self.units[*index])
    }

    pub fn read(text: &'a str) -> Result<Self, XliffRejection> {
        // The caller took off one byte order mark. The reader would skip a
        // second one without counting its bytes.
        if text.starts_with('\u{feff}') {
            return Err(malformed(text, 0, &"a second byte order mark"));
        }
        let mut reader = NsReader::from_str(text);
        let mut open: Vec<(Role, Element)> = Vec::new();
        let mut children: Vec<Element> = Vec::new();
        let (mut root, mut file, mut body, mut group) = (None, None, None, None);
        let mut units: Vec<Unit> = Vec::new();

        loop {
            let start = reader.buffer_position() as usize;
            let event = reader
                .read_event()
                .map_err(|error| malformed(text, reader.error_position() as usize, &error))?;
            let span = start..reader.buffer_position() as usize;
            let fail = |error: &dyn std::fmt::Display| malformed(text, start, error);
            // Content of a source, target or note is kept as tokens. Deeper
            // elements of a unit child belong to that child.
            let in_unit_child = open.iter().any(|(role, _)| *role == Role::UnitChild);
            match event {
                Event::Decl(declaration) => {
                    if let Some(encoding) = declaration.encoding() {
                        let encoding = encoding.map_err(|error| fail(&error))?;
                        if !encoding.eq_ignore_ascii_case(b"utf-8") {
                            return Err(XliffRejection::new(
                                "unsupported-encoding",
                                format!(
                                    "the file declares encoding '{}', and only UTF-8 files are refreshed",
                                    String::from_utf8_lossy(&encoding)
                                ),
                            ));
                        }
                    }
                }
                Event::Start(ref tag) | Event::Empty(ref tag) => {
                    let element = read_element(text, &reader, tag, span)
                        .map_err(|error| malformed(text, start, &error))?;
                    if let Some((_, child)) =
                        open.iter_mut().find(|(role, _)| *role == Role::UnitChild)
                    {
                        child.content.push(Token::Open {
                            space: element.space.clone(),
                            local: element.local.clone(),
                            attributes: element.attributes.clone(),
                        });
                    }
                    let parent = open.last().map(|(role, _)| *role);
                    let role = if in_unit_child && !element.is("trans-unit") {
                        Role::Other
                    } else {
                        role_of(text, &element, parent)?
                    };
                    let (taken, code) = match role {
                        Role::Root => (root.is_some(), "malformed-xml"),
                        Role::File => (file.is_some(), "multiple-files"),
                        Role::Body => (body.is_some(), "multiple-bodies"),
                        _ => (false, ""),
                    };
                    if taken {
                        return Err(XliffRejection::new(
                            code,
                            format!(
                                "a second <{}> starts on line {}, and a language file has one",
                                element.local,
                                line_of(text, start)
                            ),
                        ));
                    }
                    if matches!(event, Event::Start(_)) {
                        open.push((role, element));
                        continue;
                    }
                    finish(
                        text,
                        role,
                        element,
                        &mut open,
                        &mut children,
                        &mut units,
                        (&mut root, &mut file, &mut body, &mut group),
                    )?;
                }
                Event::End(_) => {
                    // The reader refuses an end tag without its start tag.
                    let (role, mut element) = open
                        .pop()
                        .ok_or_else(|| fail(&"end tag without a start tag"))?;
                    element.close = span;
                    finish(
                        text,
                        role,
                        element,
                        &mut open,
                        &mut children,
                        &mut units,
                        (&mut root, &mut file, &mut body, &mut group),
                    )?;
                }
                Event::Text(data) => {
                    let data = data.xml10_content().map_err(|error| fail(&error))?;
                    push_text(&mut open, &data).map_err(|error| fail(&error))?;
                }
                Event::CData(data) => {
                    let data = data.xml10_content().map_err(|error| fail(&error))?;
                    push_text(&mut open, &data).map_err(|error| fail(&error))?;
                }
                Event::GeneralRef(reference) => {
                    let resolved = super::format::resolve_reference(&reference)
                        .map_err(|error| fail(&error))?;
                    push_text(&mut open, &resolved).map_err(|error| fail(&error))?;
                }
                Event::Eof => break,
                Event::Comment(_) | Event::PI(_) | Event::DocType(_) => {}
            }
        }

        if let Some((_, element)) = open.last() {
            return Err(malformed(
                text,
                element.tag.start,
                &format!("<{}> is not closed at end of file", element.local),
            ));
        }
        let missing = |code, name: &str| {
            XliffRejection::new(code, format!("the file has no <{name}> element"))
        };
        let root = root.ok_or_else(|| missing("not-xliff", "xliff"))?;
        let file = file.ok_or_else(|| missing("missing-file", "file"))?;
        let body = body.ok_or_else(|| missing("missing-body", "body"))?;

        let mut by_id: HashMap<String, usize> = HashMap::new();
        for (index, unit) in units.iter().enumerate() {
            if let Some(first) = by_id.insert(unit.id.clone(), index) {
                return Err(XliffRejection::new(
                    "duplicate-unit-id",
                    format!(
                        "trans-unit id '{}' is on line {} and on line {}",
                        unit.id,
                        line_of(text, units[first].element.tag.start),
                        line_of(text, unit.element.tag.start)
                    ),
                ));
            }
        }
        Ok(Self {
            text,
            root,
            file,
            body,
            group,
            units,
            by_id,
        })
    }
}

/// The 1-based line of a byte offset.
pub(super) fn line_of(text: &str, offset: usize) -> usize {
    text.as_bytes()[..offset.min(text.len())]
        .iter()
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

fn malformed(text: &str, offset: usize, error: &dyn std::fmt::Display) -> XliffRejection {
    XliffRejection::new(
        "malformed-xml",
        format!("line {}: {error}", line_of(text, offset)),
    )
}

/// The role of an element that starts under `parent`, or the refusal of a file
/// that is not XLIFF 1.2 or has a unit outside the body.
fn role_of(text: &str, element: &Element, parent: Option<Role>) -> Result<Role, XliffRejection> {
    let Some(parent) = parent else {
        if let ("xliff", Space::Other(namespace)) = (element.local.as_str(), &element.space) {
            return Err(XliffRejection::new(
                "unsupported-version",
                format!("the root namespace is '{namespace}', and only XLIFF 1.2 is refreshed"),
            ));
        }
        if !element.is("xliff") {
            return Err(XliffRejection::new(
                "not-xliff",
                format!("the root element is <{}>", element.local),
            ));
        }
        return match element.attribute("version") {
            Some("1.2") => Ok(Role::Root),
            version => Err(XliffRejection::new(
                "unsupported-version",
                format!(
                    "the file is XLIFF {}, and only XLIFF 1.2 is refreshed",
                    version.unwrap_or("without a version")
                ),
            )),
        };
    };
    if element.is("trans-unit") {
        return match parent {
            Role::Body | Role::Group => Ok(Role::Unit),
            _ => Err(XliffRejection::new(
                "misplaced-unit",
                format!(
                    "trans-unit '{}' on line {} is not in the <body> or one of its groups",
                    element.attribute("id").unwrap_or_default(),
                    line_of(text, element.tag.start)
                ),
            )),
        };
    }
    Ok(match parent {
        Role::Root if element.is("file") => Role::File,
        Role::File if element.is("body") => Role::Body,
        Role::Body | Role::Group if element.is("group") => Role::Group,
        Role::Unit => Role::UnitChild,
        _ => Role::Other,
    })
}

/// Record an element whose end is known.
#[allow(clippy::type_complexity)]
fn finish(
    text: &str,
    role: Role,
    element: Element,
    open: &mut [(Role, Element)],
    children: &mut Vec<Element>,
    units: &mut Vec<Unit>,
    (root, file, body, group): (
        &mut Option<Element>,
        &mut Option<Element>,
        &mut Option<Element>,
        &mut Option<Element>,
    ),
) -> Result<(), XliffRejection> {
    match role {
        Role::Root => *root = Some(element),
        Role::File => *file = Some(element),
        Role::Body => *body = Some(element),
        Role::Group => {
            let in_body = open.last().is_some_and(|(role, _)| *role == Role::Body);
            if in_body && group.is_none() {
                *group = Some(element);
            }
        }
        Role::UnitChild => children.push(element),
        Role::Unit => units.push(read_unit(text, element, std::mem::take(children))?),
        Role::Other => {
            if let Some((_, child)) = open.iter_mut().find(|(role, _)| *role == Role::UnitChild) {
                child.content.push(Token::Close);
            }
        }
    }
    Ok(())
}

/// A unit the refresh can match: it has an id, one source and at most one
/// target.
fn read_unit(text: &str, element: Element, children: Vec<Element>) -> Result<Unit, XliffRejection> {
    let line = line_of(text, element.tag.start);
    let id = match element.attribute("id") {
        Some(id) if !id.trim().is_empty() => id.to_string(),
        _ => {
            return Err(XliffRejection::new(
                "missing-unit-id",
                format!("the trans-unit on line {line} has no id"),
            ))
        }
    };
    let count = |local: &str| children.iter().filter(|child| child.is(local)).count();
    let refuse = |code, problem: &str| {
        Err(XliffRejection::new(
            code,
            format!("trans-unit '{id}' on line {line} has {problem}"),
        ))
    };
    match (count("source"), count("target")) {
        (0, _) => refuse("missing-source", "no <source>"),
        (1, 0 | 1) => Ok(Unit {
            id,
            element,
            children,
        }),
        (1, _) => refuse("duplicate-target", "more than one <target>"),
        _ => refuse("duplicate-source", "more than one <source>"),
    }
}

/// Add text to the open source, target or note.
fn push_text(open: &mut [(Role, Element)], text: &str) -> Result<(), &'static str> {
    if open.is_empty() && !text.trim().is_empty() {
        return Err("text outside the root element");
    }
    let Some((_, child)) = open.iter_mut().find(|(role, _)| *role == Role::UnitChild) else {
        return Ok(());
    };
    match child.content.last_mut() {
        Some(Token::Text(existing)) => existing.push_str(text),
        _ if text.is_empty() => {}
        _ => child.content.push(Token::Text(text.to_string())),
    }
    Ok(())
}

fn read_element(
    text: &str,
    reader: &NsReader<&[u8]>,
    tag: &BytesStart<'_>,
    span: Range<usize>,
) -> Result<Element, Box<dyn std::error::Error>> {
    let name = std::str::from_utf8(tag.name().into_inner())?.to_string();
    let local = std::str::from_utf8(tag.local_name().into_inner())?.to_string();
    let (resolved, _) = reader.resolver().resolve_element(QName(name.as_bytes()));
    let mut element = Element {
        space: space_of(resolved, true)?,
        prefix: name[..name.len() - local.len()].to_string(),
        local,
        attributes: Vec::new(),
        value_spans: Vec::new(),
        close: span.end..span.end,
        tag: span,
        content: Vec::new(),
    };
    for attribute in tag.attributes() {
        let attribute = attribute?;
        if attribute.key.as_namespace_binding().is_some() {
            continue;
        }
        let (resolved, local) = reader.resolver().resolve_attribute(attribute.key);
        element.attributes.push(Attribute {
            space: space_of(resolved, false)?,
            local: std::str::from_utf8(local.into_inner())?.to_string(),
            value: attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)?
                .into_owned(),
        });
        // The reader borrows the value from `text`, so its address gives the
        // offset.
        let start = (attribute.value.as_ptr() as usize)
            .checked_sub(text.as_ptr() as usize)
            .filter(|start| element.tag.contains(start))
            .ok_or("the position of an attribute value is unknown")?;
        element
            .value_spans
            .push(start..start + attribute.value.len());
    }
    Ok(element)
}

/// `element` is true for an element name. Some tools leave out the XLIFF
/// namespace, so an element without a namespace counts as XLIFF. A document
/// mixing both is still read by element name.
fn space_of(resolved: ResolveResult<'_>, element: bool) -> Result<Space, String> {
    match resolved {
        ResolveResult::Unbound if element => Ok(Space::Xliff),
        ResolveResult::Unbound => Ok(Space::None),
        ResolveResult::Bound(namespace) => {
            let namespace =
                std::str::from_utf8(namespace.into_inner()).map_err(|e| e.to_string())?;
            Ok(match namespace {
                XLIFF_NAMESPACE => Space::Xliff,
                XML_NAMESPACE => Space::Xml,
                other => Space::Other(other.to_string()),
            })
        }
        ResolveResult::Unknown(prefix) => Err(format!(
            "the namespace prefix '{}' is not declared",
            String::from_utf8_lossy(&prefix)
        )),
    }
}
