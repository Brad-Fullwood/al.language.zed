//! Bringing a language `.xlf` up to date with the generated `.g.xlf`.
//!
//! The refresh edits the text of the language file in place. Everything the
//! translator or their tool wrote keeps its bytes: targets with their inline
//! elements, unit attributes, notes, namespace declarations, unit order, line
//! endings and the byte order mark. The refresh writes the source text, the
//! Developer and Xliff Generator notes and a few attributes from the generated
//! file, the review state of a unit whose source changed, the note that marks
//! a removed unit, and new units.

use std::collections::HashSet;
use std::ops::Range;

use super::document::{Attribute, Document, Element, Space, Token, Unit, XliffRejection};
use super::*;

/// The `from` values of the notes the generated file owns.
const GENERATED_NOTES: [&str; 2] = ["Developer", "Xliff Generator"];

/// Unit attributes taken from the generated file when it has them. Every other
/// attribute of an existing unit belongs to the translator.
const GENERATED_ATTRIBUTES: [&str; 3] = ["al-object-target", "maxwidth", "size-unit"];

/// The `from` value of the note that marks a unit the generated file no longer
/// has. A note is core XLIFF 1.2, so other tools show it and keep it, and the
/// unit's `state`, `state-qualifier` and `approved` stay as they were.
/// `translate="no"` would also say it, but a translator can set that too, and a
/// returning unit could not tell the two apart.
pub(super) const REMOVED_NOTE: &str = "al-explorer xlf refresh";
const REMOVED_TEXT: &str = "This text is no longer in the generated translation file.";

/// Result of refreshing a language XLIFF against the generated XLIFF.
#[derive(Debug, Default, Serialize)]
pub struct RefreshResult {
    /// IDs of newly added translation units (in g.xlf but not in lang xlf)
    pub added: Vec<String>,
    /// IDs of units where source text changed (needs review)
    pub changed: Vec<String>,
    /// IDs of units removed from g.xlf (obsolete in lang xlf)
    pub removed: Vec<String>,
    /// Number of units with an unchanged source whose translation was read
    /// back from the new file and found equal
    pub preserved: usize,
}

/// The new text of a language file and what the refresh did.
#[derive(Debug)]
pub struct RefreshedFile {
    pub content: String,
    pub result: RefreshResult,
}

/// Why a refresh wrote nothing, and which input has the problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshError {
    Generated(XliffRejection),
    Language(XliffRejection),
}

/// Refresh the language file `language` against the generated file `generated`.
///
/// - A unit in both files keeps its translation and takes the generated notes.
/// - When its source changed, the new source is written, its target gets the
///   state `needs-review-translation` and an `approved="yes"` becomes `no`.
/// - A unit only in `generated` is added after the unit it follows there, with
///   an empty target in state `new`.
/// - A unit only in `language` stays and gets the `REMOVED_NOTE` note, which is
///   deleted when the unit is generated again.
///
/// The paths are read for their names only, to fill in a `target-language` or
/// `original` the file header does not have. An input whose units cannot be
/// identified, or a change that would lose translator data, is an error.
pub fn refresh_language_file(
    generated: &str,
    language: &str,
    generated_path: &Path,
    language_path: &Path,
) -> Result<RefreshedFile, RefreshError> {
    let (_, generated) = split_byte_order_mark(generated);
    let (byte_order_mark, language) = split_byte_order_mark(language);
    let generated = Document::read(generated).map_err(RefreshError::Generated)?;
    let refresh = || -> Result<RefreshedFile, XliffRejection> {
        let document = Document::read(language)?;
        let names = (generated_path, language_path);
        let (edits, mut result) = Plan::new(&generated, &document).run(names)?;
        let content = edits.apply(language);

        let output = Document::read(&content).map_err(|rejection| {
            XliffRejection::new(
                "not-preserved",
                format!("the refreshed file does not read back: {rejection}"),
            )
        })?;
        result.preserved = verify(&generated, &document, &output)?;
        let (again, _) = Plan::new(&generated, &output).run(names)?;
        if let Some((range, _)) = again.0.first() {
            return Err(XliffRejection::new(
                "not-preserved",
                format!(
                    "a second refresh would change line {} again",
                    super::document::line_of(&content, range.start)
                ),
            ));
        }
        Ok(RefreshedFile {
            content: format!("{byte_order_mark}{content}"),
            result,
        })
    };
    refresh().map_err(RefreshError::Language)
}

fn split_byte_order_mark(text: &str) -> (&str, &str) {
    match text.strip_prefix('\u{feff}') {
        Some(rest) => text.split_at(text.len() - rest.len()),
        None => ("", text),
    }
}

/// Replacements of byte ranges of the language file.
#[derive(Default)]
struct Edits(Vec<(Range<usize>, String)>);

impl Edits {
    fn replace(&mut self, range: Range<usize>, text: impl Into<String>) {
        self.0.push((range, text.into()));
    }

    fn insert(&mut self, at: usize, text: impl Into<String>) {
        self.replace(at..at, text);
    }

    fn apply(mut self, text: &str) -> String {
        // An insertion sorts before a replacement that starts at the same
        // place, and insertions at one place keep the order they were made in.
        self.0.sort_by_key(|(range, _)| (range.start, range.end));
        let mut output = String::with_capacity(text.len());
        let mut copied = 0;
        for (range, replacement) in &self.0 {
            output.push_str(&text[copied..range.start]);
            output.push_str(replacement);
            copied = range.end;
        }
        output.push_str(&text[copied..]);
        output
    }

    fn set_attribute(&mut self, text: &str, element: &Element, name: &str, value: &str) {
        if element.attribute(name) == Some(value) {
            return;
        }
        match element.attribute_value_span(name) {
            Some(span) => self.replace(span, escape_attribute(value)),
            None => self.insert(
                start_tag_end(text, element),
                format!(" {name}=\"{}\"", escape_attribute(value)),
            ),
        }
    }

    /// Replace the content of `element` with `content`, which is escaped XML.
    fn set_content(&mut self, text: &str, element: &Element, content: String) {
        if element.self_closing() {
            let name = format!("{}{}", element.prefix, element.local);
            self.replace(
                start_tag_end(text, element)..element.tag.end,
                format!(">{content}</{name}>"),
            );
        } else {
            self.replace(element.inner(), content);
        }
    }

    /// Delete `element` with the white space in front of it, so that deleting
    /// an element the refresh inserted gives back the original bytes.
    fn remove(&mut self, text: &str, element: &Element) {
        let span = element.span();
        let lead = leading_space(text, span.start).len();
        self.replace(span.start - lead..span.end, "");
    }
}

/// Where the attributes of a start tag end.
fn start_tag_end(text: &str, element: &Element) -> usize {
    let tag = &text[element.tag.clone()];
    let tag = tag.strip_suffix('>').unwrap_or(tag);
    let tag = tag.strip_suffix('/').unwrap_or(tag);
    element.tag.start + tag.trim_end().len()
}

/// The line break and indentation in front of `offset`, or the spaces when
/// there is no line break.
fn leading_space(text: &str, offset: usize) -> &str {
    let before = &text[..offset];
    let space = &before[before.trim_end_matches([' ', '\t', '\r', '\n']).len()..];
    match space.rfind('\n') {
        Some(newline) if space[..newline].ends_with('\r') => &space[newline - 1..],
        Some(newline) => &space[newline..],
        None => space,
    }
}

fn escape_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('\r', "&#13;")
}

/// Escape a value for either quote. A literal line break or tab in an
/// attribute reads back as a space.
fn escape_attribute(value: &str) -> String {
    xml_escape(value)
        .replace('\t', "&#9;")
        .replace('\n', "&#10;")
        .replace('\r', "&#13;")
}

/// The text of an element's content with each inline element written as its
/// `equiv-text`. Foreign markup and placeholders without a known equivalent
/// cannot safely be compared with plain AL text.
fn flattened(content: &[Token]) -> Option<String> {
    let mut flat = String::new();
    // For each open element, whether it stands for other text.
    let mut elements: Vec<bool> = Vec::new();
    for token in content {
        match token {
            Token::Text(_) if elements.contains(&true) => {}
            Token::Text(text) => flat.push_str(text),
            Token::Open {
                space: Space::Xliff,
                local,
                attributes,
            } => {
                // A tool's namespaced attribute can share the local name.
                let equivalent = attributes.iter().find(|attribute| {
                    attribute.space == Space::None && attribute.local == "equiv-text"
                });
                let marks_text = matches!(local.as_str(), "g" | "mrk" | "sub");
                if let Some(attribute) = equivalent.filter(|_| !marks_text) {
                    flat.push_str(&attribute.value);
                } else if !marks_text {
                    return None;
                }
                elements.push(!marks_text);
            }
            Token::Open { .. } => return None,
            Token::Close => {
                elements.pop();
            }
        }
    }
    Some(flat)
}

fn has_inline_elements(element: &Element) -> bool {
    element
        .content
        .iter()
        .any(|token| matches!(token, Token::Open { .. }))
}

/// Whether the language file's source still says what the generated one does. A
/// translation tool may have turned a `%1` of the source into an element.
fn same_source(generated: &Element, language: &Element) -> bool {
    generated.content == language.content
        || flattened(&language.content)
            .is_some_and(|text| Some(text) == flattened(&generated.content))
}

/// Decides the edits for one pair of files.
struct Plan<'a> {
    generated: &'a Document<'a>,
    language: &'a Document<'a>,
    edits: Edits,
    result: RefreshResult,
}

impl<'a> Plan<'a> {
    fn new(generated: &'a Document<'a>, language: &'a Document<'a>) -> Self {
        Self {
            generated,
            language,
            edits: Edits::default(),
            result: RefreshResult::default(),
        }
    }

    fn run(mut self, names: (&Path, &Path)) -> Result<(Edits, RefreshResult), XliffRejection> {
        self.header(names)?;
        self.units()?;
        for unit in &self.language.units {
            if self.generated.unit(&unit.id).is_some() {
                continue;
            }
            self.mark_removed(unit);
            self.result.removed.push(unit.id.clone());
        }
        self.result.removed.sort();
        Ok((self.edits, self.result))
    }

    /// Fill in the header attributes the file does not have. Declared values
    /// stay.
    fn header(
        &mut self,
        (generated_path, language_path): (&Path, &Path),
    ) -> Result<(), XliffRejection> {
        let text = self.language.text;
        let file = &self.language.file;
        let declared = |element: &'a Element, name: &str| {
            element
                .attribute(name)
                .map(str::trim)
                .filter(|value| !value.is_empty())
        };
        let generated_source = declared(&self.generated.file, "source-language");
        match (generated_source, declared(file, "source-language")) {
            (generated, None) => self.edits.set_attribute(
                text,
                file,
                "source-language",
                generated.unwrap_or("en-US"),
            ),
            (Some(generated), Some(language)) if !same_language(generated, language) => {
                return Err(XliffRejection::new(
                    "source-language-mismatch",
                    format!(
                        "the file translates from '{language}', and the generated file is in '{generated}'"
                    ),
                ));
            }
            _ => {}
        }
        if declared(file, "target-language").is_none() {
            let culture = culture_of_file_name(language_path).ok_or_else(|| {
                XliffRejection::new(
                    "unknown-target-language",
                    "the <file> element has no target-language, and the file name does not end in a culture such as App.fr-FR.xlf",
                )
            })?;
            self.edits
                .set_attribute(text, file, "target-language", culture);
        }
        if declared(file, "original").is_none() {
            let name = declared(&self.generated.file, "original")
                .or_else(|| {
                    let name = generated_path.file_name()?.to_str()?;
                    Some(name.trim_end_matches(".xlf").trim_end_matches(".g"))
                })
                .filter(|name| !name.is_empty())
                .unwrap_or("App");
            self.edits.set_attribute(text, file, "original", name);
        }
        Ok(())
    }

    fn units(&mut self) -> Result<(), XliffRejection> {
        // The language unit the next new unit goes after.
        let mut previous: Option<&Unit> = None;
        let mut without_previous: Vec<&Unit> = Vec::new();
        for generated in &self.generated.units {
            match self.language.unit(&generated.id) {
                Some(language) => {
                    self.merge(generated, language)?;
                    previous = Some(language);
                }
                None => {
                    self.result.added.push(generated.id.clone());
                    match previous {
                        Some(unit) => {
                            let (lead, child_lead) = self.layout(unit);
                            let added = self.render_unit(generated, child_lead, lead)?;
                            self.edits
                                .insert(unit.element.span().end, format!("{lead}{added}"));
                        }
                        None => without_previous.push(generated),
                    }
                }
            }
        }
        self.add_at_start(&without_previous)
    }

    /// The white space in front of a unit and of its children.
    fn layout(&self, unit: &Unit) -> (&'a str, &'a str) {
        let text = self.language.text;
        (
            leading_space(text, unit.element.tag.start),
            leading_space(text, unit.children[0].tag.start),
        )
    }

    /// Add the units that no unit of the language file precedes.
    fn add_at_start(&mut self, added: &[&Unit]) -> Result<(), XliffRejection> {
        if added.is_empty() {
            return Ok(());
        }
        let text = self.language.text;
        if let Some(first) = self.language.units.first() {
            let (lead, child_lead) = self.layout(first);
            for unit in added {
                let unit = self.render_unit(unit, child_lead, lead)?;
                self.edits
                    .insert(first.element.tag.start, format!("{unit}{lead}"));
            }
            return Ok(());
        }
        // A file without units has no unit to copy the layout from.
        let body = &self.language.body;
        let container = self.language.group.as_ref().unwrap_or(body);
        let lead = leading_space(text, container.tag.start);
        let step = if lead.contains('\n') { "  " } else { "" };
        let wrap = self.language.group.is_none();
        let unit_lead = format!("{lead}{step}{}", if wrap { step } else { "" });
        let mut content = String::new();
        if wrap {
            content.push_str(&format!("{lead}{step}<{}group id=\"body\">", body.prefix));
        }
        for unit in added {
            content.push_str(&unit_lead);
            content.push_str(&self.render_unit(unit, &format!("{unit_lead}{step}"), &unit_lead)?);
        }
        if wrap {
            content.push_str(&format!("{lead}{step}</{}group>", body.prefix));
        }
        let inner = &text[container.inner()];
        if inner.trim().is_empty() {
            self.edits
                .set_content(text, container, format!("{content}{lead}"));
        } else {
            self.edits
                .insert(container.tag.end + inner.trim_end().len(), content);
        }
        Ok(())
    }

    fn merge(&mut self, generated: &Unit, language: &Unit) -> Result<(), XliffRejection> {
        let text = self.language.text;
        let refuse = |code, problem: &str| {
            Err(XliffRejection::new(
                code,
                format!("trans-unit '{}' {problem}", language.id),
            ))
        };
        for name in GENERATED_ATTRIBUTES {
            // alc writes `size-unit` on every unit. It has a meaning with
            // `maxwidth` only.
            if name == "size-unit" && generated.element.attribute("maxwidth").is_none() {
                continue;
            }
            if let Some(value) = generated.element.attribute(name) {
                self.edits
                    .set_attribute(text, &language.element, name, value);
            }
        }

        let (new_source, source) = (generated.source(), language.source());
        if !same_source(new_source, source) {
            if has_inline_elements(source) && flattened(&source.content).is_none() {
                return refuse(
                    "unreadable-source",
                    "has foreign source markup or a placeholder without unprefixed equiv-text. Check the original source in your translation tool and re-export it as XLIFF with the correct placeholder text before refreshing",
                );
            }
            if language.child("seg-source").is_some() {
                return refuse(
                    "segmented-source",
                    "has a changed source and a <seg-source> made from the old one",
                );
            }
            let content = self
                .render_content(&new_source.content, &language.element.prefix)
                .map_err(|problem| {
                    XliffRejection::new(
                        "unsupported-content",
                        format!(
                            "the generated source of trans-unit '{}' {problem}",
                            language.id
                        ),
                    )
                })?;
            self.edits.set_content(text, source, content);
            if let Some(target) = language.target().filter(|target| is_translated(target)) {
                self.edits
                    .set_attribute(text, target, "state", "needs-review-translation");
            }
            if language.element.attribute("approved") == Some("yes") {
                self.edits
                    .set_attribute(text, &language.element, "approved", "no");
            }
            self.result.changed.push(language.id.clone());
        }

        for note in language.notes(REMOVED_NOTE) {
            self.edits.remove(text, note);
        }
        self.notes(generated, language)
    }

    /// Give the unit the notes of the generated file. Notes from anyone else
    /// stay.
    fn notes(&mut self, generated: &Unit, language: &Unit) -> Result<(), XliffRejection> {
        let text = self.language.text;
        let (_, child_lead) = self.layout(language);
        let mut after = language
            .children
            .iter()
            .filter(|child| {
                ["source", "seg-source", "target"]
                    .iter()
                    .any(|name| child.is(name))
            })
            .map(|child| child.span().end)
            .max()
            .unwrap_or(language.element.tag.end);
        for from in GENERATED_NOTES {
            let (wanted, present) = (generated.notes(from), language.notes(from));
            for (index, wanted) in wanted.iter().enumerate() {
                match present.get(index) {
                    Some(note) => {
                        if note.text() != wanted.text() {
                            let content = self.line_breaks(&escape_text(&wanted.text()));
                            self.edits.set_content(text, note, content);
                        }
                        after = note.span().end;
                    }
                    // An empty note says the same as no note.
                    None if wanted.text().is_empty() => {}
                    None => {
                        let note =
                            self.render_note(wanted, &language.element.prefix, &language.id)?;
                        self.edits.insert(after, format!("{child_lead}{note}"));
                    }
                }
            }
            for note in present.iter().skip(wanted.len()) {
                self.edits.remove(text, note);
            }
        }
        Ok(())
    }

    fn mark_removed(&mut self, unit: &Unit) {
        if !unit.notes(REMOVED_NOTE).is_empty() {
            return;
        }
        let (_, child_lead) = self.layout(unit);
        let last = unit.children.last().expect("a read unit has a source");
        self.edits.insert(
            last.span().end,
            format!(
                "{child_lead}<{0}note from=\"{REMOVED_NOTE}\" annotates=\"general\" priority=\"3\">{REMOVED_TEXT}</{0}note>",
                unit.element.prefix
            ),
        );
    }

    /// Write line breaks as the language file does.
    fn line_breaks(&self, text: &str) -> String {
        if self.language.text.contains("\r\n") {
            text.replace('\n', "\r\n")
        } else {
            text.to_string()
        }
    }

    fn render_unit(
        &self,
        unit: &Unit,
        child_lead: &str,
        lead: &str,
    ) -> Result<String, XliffRejection> {
        let prefix = &self.language.body.prefix;
        let unsupported = |problem: String| {
            XliffRejection::new(
                "unsupported-content",
                format!("generated trans-unit '{}' {problem}", unit.id),
            )
        };
        let source = unit.source();
        let mut xml = format!(
            "<{prefix}trans-unit{}>{child_lead}<{prefix}source{}>{}</{prefix}source>",
            render_attributes(&unit.element.attributes).map_err(unsupported)?,
            render_attributes(&source.attributes).map_err(unsupported)?,
            self.render_content(&source.content, prefix)
                .map_err(unsupported)?,
        );
        xml.push_str(&format!(
            "{child_lead}<{prefix}target state=\"new\" xml:space=\"preserve\""
        ));
        match unit.target().filter(|target| !target.content.is_empty()) {
            Some(target) => xml.push_str(&format!(
                ">{}</{prefix}target>",
                self.render_content(&target.content, prefix)
                    .map_err(unsupported)?
            )),
            None => xml.push_str("/>"),
        }
        for note in unit.children.iter().filter(|child| child.is("note")) {
            xml.push_str(child_lead);
            xml.push_str(&self.render_note(note, prefix, &unit.id)?);
        }
        xml.push_str(&format!("{lead}</{prefix}trans-unit>"));
        Ok(xml)
    }

    fn render_note(
        &self,
        note: &Element,
        prefix: &str,
        id: &str,
    ) -> Result<String, XliffRejection> {
        let attributes = render_attributes(&note.attributes).map_err(|problem| {
            XliffRejection::new(
                "unsupported-content",
                format!("a note of generated trans-unit '{id}' {problem}"),
            )
        })?;
        Ok(format!(
            "<{prefix}note{attributes}>{}</{prefix}note>",
            self.line_breaks(&escape_text(&note.text()))
        ))
    }

    /// Write generated content with the namespace prefix of the language file.
    fn render_content(&self, content: &[Token], prefix: &str) -> Result<String, String> {
        let mut xml = String::new();
        let mut open: Vec<&str> = Vec::new();
        for token in content {
            match token {
                Token::Text(text) => xml.push_str(&self.line_breaks(&escape_text(text))),
                Token::Open {
                    space: Space::Xliff,
                    local,
                    attributes,
                } => {
                    xml.push_str(&format!(
                        "<{prefix}{local}{}>",
                        render_attributes(attributes)?
                    ));
                    open.push(local);
                }
                Token::Open { local, .. } => {
                    return Err(format!("has a <{local}> element that is not XLIFF"))
                }
                Token::Close => {
                    let local = open.pop().unwrap_or_default();
                    xml.push_str(&format!("</{prefix}{local}>"));
                }
            }
        }
        Ok(xml)
    }
}

fn render_attributes(attributes: &[Attribute]) -> Result<String, String> {
    attributes
        .iter()
        .map(|attribute| {
            let prefix = match attribute.space {
                Space::None => "",
                Space::Xml => "xml:",
                _ => {
                    return Err(format!(
                        "has an attribute '{}' that is not XLIFF",
                        attribute.local
                    ))
                }
            };
            Ok(format!(
                " {prefix}{}=\"{}\"",
                attribute.local,
                escape_attribute(&attribute.value)
            ))
        })
        .collect()
}

/// Whether a target holds a translation, which a changed source puts in doubt.
fn is_translated(target: &Element) -> bool {
    let untouched = matches!(
        target.attribute("state"),
        None | Some("new" | "needs-translation")
    );
    !untouched || has_inline_elements(target) || !target.text().trim().is_empty()
}

/// `en` and `en-US` are the same language for comparing source text.
fn same_language(left: &str, right: &str) -> bool {
    let primary = |tag: &str| {
        tag.split(['-', '_'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase()
    };
    primary(left) == primary(right)
}

/// The culture in a language file's name, `fr-FR` in `App.fr-FR.xlf`.
fn culture_of_file_name(path: &Path) -> Option<&str> {
    let stem = path.file_stem()?.to_str()?;
    let culture = stem.rsplit('.').next()?;
    let mut parts = culture.split('-');
    let letters = |part: &str| part.chars().all(|c| c.is_ascii_alphabetic());
    let language = parts.next()?;
    ((2..=3).contains(&language.len())
        && letters(language)
        && parts.all(|part| {
            (2..=8).contains(&part.len()) && part.chars().all(|c| c.is_ascii_alphanumeric())
        }))
    .then_some(culture)
}

/// Compare every unit of the language file with the refreshed file, read back.
/// Returns the number of units with an unchanged source.
pub(super) fn verify(
    generated: &Document<'_>,
    language: &Document<'_>,
    output: &Document<'_>,
) -> Result<usize, XliffRejection> {
    let raw =
        |document: &Document<'_>, element: &Element| document.text[element.span()].to_string();
    // What the refresh does not own, in document order.
    let kept = |document: &Document<'_>, unit: &Unit| -> Vec<String> {
        unit.children
            .iter()
            .filter(|child| !child.is("source") && !child.is("target"))
            .filter(|child| {
                let from = child.attribute("from").unwrap_or_default();
                !(child.is("note") && (GENERATED_NOTES.contains(&from) || from == REMOVED_NOTE))
            })
            .map(|child| raw(document, child))
            .collect()
    };
    let attributes = |element: &Element, without: &[&str]| -> Vec<Attribute> {
        element
            .attributes
            .iter()
            .filter(|attribute| !without.contains(&attribute.local.as_str()))
            .cloned()
            .collect()
    };
    let lost = |unit: &Unit, what: &str| {
        XliffRejection::new(
            "not-preserved",
            format!(
                "the refresh would change the {what} of trans-unit '{}'",
                unit.id
            ),
        )
    };

    let header: HashSet<Attribute> = attributes(&output.file, &[]).into_iter().collect();
    let declared = language
        .file
        .attributes
        .iter()
        .filter(|attribute| !attribute.value.trim().is_empty());
    if language.text[language.root.tag.clone()] != output.text[output.root.tag.clone()]
        || declared
            .clone()
            .any(|attribute| !header.contains(attribute))
    {
        return Err(XliffRejection::new(
            "not-preserved",
            "the refresh would change the file header",
        ));
    }

    let mut preserved = 0;
    for before in &language.units {
        let after = output
            .unit(&before.id)
            .ok_or_else(|| lost(before, "presence"))?;
        let new = generated.unit(&before.id);
        let unchanged = new.is_none_or(|new| same_source(new.source(), before.source()));
        let mut unit_attributes = GENERATED_ATTRIBUTES.to_vec();
        let mut target_attributes = Vec::new();
        if !unchanged {
            unit_attributes.push("approved");
            target_attributes.push("state");
        }
        if attributes(&before.element, &unit_attributes)
            != attributes(&after.element, &unit_attributes)
        {
            return Err(lost(before, "attributes"));
        }
        let target = |document: &Document<'_>, unit: &Unit| {
            unit.target().map(|target| {
                (
                    document.text[target.inner()].to_string(),
                    target.content.clone(),
                    attributes(target, &target_attributes),
                )
            })
        };
        if target(language, before) != target(output, after) {
            return Err(lost(before, "target"));
        }
        if kept(language, before) != kept(output, after) {
            return Err(lost(before, "notes"));
        }
        let Some(new) = new else {
            continue;
        };
        if GENERATED_NOTES.iter().any(|from| {
            let text = |unit: &Unit| -> Vec<String> {
                let notes = unit.notes(from).into_iter().map(Element::text);
                notes.filter(|text| !text.is_empty()).collect()
            };
            text(new) != text(after)
        }) {
            return Err(lost(before, "generated notes"));
        }
        if !same_source(new.source(), after.source()) {
            return Err(lost(before, "source"));
        }
        if unchanged {
            preserved += 1;
        }
    }
    match generated
        .units
        .iter()
        .find(|unit| output.unit(&unit.id).is_none())
    {
        Some(unit) => Err(lost(unit, "presence")),
        None => Ok(preserved),
    }
}

/// Find all translation units that have no target translation.
///
/// Returns units where `target` is `None` or empty, sorted by id. The caller
/// builds its input from a `HashMap`'s values, so without the sort the
/// `xlf.untranslated` output came out in a different order on every run.
pub fn find_untranslated(units: &[TranslationUnit]) -> Vec<&TranslationUnit> {
    let mut untranslated: Vec<&TranslationUnit> = units
        .iter()
        .filter(|u| {
            u.target
                .as_deref()
                .map(|t| t.trim().is_empty())
                .unwrap_or(true)
        })
        .filter(|u| u.state != TranslationState::Final && !u.removed)
        .collect();
    untranslated.sort_by(|a, b| a.id.cmp(&b.id));
    untranslated
}
